// Modified by CrabServer. See PATCH.md for scheduling changes.
use std::{
    collections::VecDeque,
    io::SeekFrom,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Poll, Waker},
    time::Instant,
};

use anyhow::Context;
use dashmap::DashMap;

use librqbit_core::{
    constants::CHUNK_SIZE,
    lengths::{ChunkInfo, CurrentPiece, Lengths, ValidPieceIndex},
};
use tokio::{
    io::{AsyncRead, AsyncSeek},
    sync::OwnedSemaphorePermit,
};
use tracing::{debug, trace};

use crate::{ManagedTorrent, file_info::FileInfo, storage::TorrentStorage};

use super::{ManagedTorrentHandle, TorrentMetadata};

type StreamId = usize;

// 32 mb lookahead by default.
const PER_STREAM_BUF_DEFAULT: u64 = 32 * 1024 * 1024;

struct StreamState {
    read_ahead_bytes: u64,
    partial_reads: PartialReads,
    file_id: usize,
    file_len: u64,
    file_abs_offset: u64,
    position: u64,
    waker: Option<Waker>,
}

impl StreamState {
    fn current_piece(&self, lengths: &Lengths) -> Option<CurrentPiece> {
        lengths.compute_current_piece(self.position, self.file_abs_offset)
    }

    fn window(&self, lengths: &Lengths) -> std::ops::Range<u32> {
        let start = self.file_abs_offset + self.position.min(self.file_len);
        let end = start
            .saturating_add(self.read_ahead_bytes)
            .min(self.file_abs_offset + self.file_len);
        let dpl = lengths.default_piece_length();
        if start == end {
            return 0..0;
        }
        let start_id = (start / dpl as u64).try_into().unwrap();
        let end_id = end.div_ceil(dpl as u64).try_into().unwrap();
        start_id..end_id
    }

    fn queue<'a>(&self, lengths: &'a Lengths) -> impl Iterator<Item = ValidPieceIndex> + use<'a> {
        self.window(lengths)
            .filter_map(|i| lengths.validate_piece_index(i))
    }
}

#[derive(Default)]
pub(crate) struct TorrentStreams {
    next_stream_id: AtomicUsize,
    check_partial_reads: AtomicBool,
    hash_failed: AtomicBool,
    streams: DashMap<StreamId, StreamState>,
}

impl TorrentStreams {
    fn next_id(&self) -> usize {
        self.next_stream_id.fetch_add(1, Ordering::Relaxed)
    }

    fn register_waker(&self, stream_id: StreamId, waker: Waker) {
        if let Some(mut s) = self.streams.get_mut(&stream_id) {
            let vm = s.value_mut();
            vm.waker = Some(waker);
        }
    }

    pub(crate) fn is_current_piece(&self, piece: ValidPieceIndex, lengths: &Lengths) -> bool {
        self.streams
            .iter()
            .any(|stream| stream.queue(lengths).next() == Some(piece))
    }

    pub(crate) fn windows(&self, lengths: &Lengths) -> Vec<std::ops::Range<u32>> {
        self.streams.iter().map(|s| s.window(lengths)).collect()
    }

    // Visit each stream's current piece before any stream's read-ahead.
    pub(crate) fn iter_next_pieces<'a>(
        &'a self,
        lengths: &'a Lengths,
    ) -> impl Iterator<Item = ValidPieceIndex> + 'a {
        struct Interleave<I> {
            all: VecDeque<I>,
        }

        impl<I: Iterator<Item = ValidPieceIndex>> Iterator for Interleave<I> {
            type Item = ValidPieceIndex;

            fn next(&mut self) -> Option<Self::Item> {
                while let Some(mut it) = self.all.pop_front() {
                    if let Some(piece) = it.next() {
                        self.all.push_back(it);
                        return Some(piece);
                    }
                }
                None
            }
        }

        let mut all: Vec<_> = self.streams.iter().map(|s| s.queue(lengths)).collect();

        // Shuffle to decrease determinism and make queueing fairer.
        use rand::seq::SliceRandom;
        all.shuffle(&mut rand::rng());

        Interleave { all: all.into() }
    }

    pub(crate) fn wake_streams_on_piece_completed(
        &self,
        piece_id: ValidPieceIndex,
        lengths: &Lengths,
    ) {
        for mut w in self.streams.iter_mut() {
            if w.value().current_piece(lengths).map(|p| p.id) == Some(piece_id)
                && let Some(waker) = w.value_mut().waker.take()
            {
                debug!(
                    stream_id = *w.key(),
                    piece_id = piece_id.get(),
                    "waking stream"
                );
                waker.wake();
            }
        }
    }

    pub(crate) fn note_hash_failure(&self) {
        self.hash_failed.store(true, Ordering::Release);
    }

    pub(crate) fn waiting_start_block(
        &self,
        piece: ValidPieceIndex,
        lengths: &Lengths,
    ) -> Option<u32> {
        if !self.check_partial_reads.load(Ordering::Acquire)
            || self.hash_failed.load(Ordering::Acquire)
        {
            return None;
        }
        self.streams.iter().find_map(|stream| {
            if stream.waker.is_none()
                || !matches!(stream.partial_reads, PartialReads::UntilHashFailure)
            {
                return None;
            }
            let current = stream.current_piece(lengths)?;
            (current.id == piece).then_some(current.piece_offset / CHUNK_SIZE)
        })
    }

    pub(crate) fn wake_responsive_readers(&self, chunk: &ChunkInfo, lengths: &Lengths) {
        if !self.check_partial_reads.load(Ordering::Acquire) {
            return;
        }
        for mut stream in self.streams.iter_mut() {
            if stream.partial_reads.allowed(self)
                && stream.waker.is_some()
                && let Some(position) = stream.current_piece(lengths)
                && position.id == chunk.piece_index
                && (chunk.offset..chunk.offset + chunk.size).contains(&position.piece_offset)
                && let Some(waker) = stream.waker.take()
            {
                waker.wake();
            }
        }
    }

    fn drop_stream(&self, stream_id: StreamId) -> Option<StreamState> {
        debug!(stream_id, "dropping stream");
        self.streams.remove(&stream_id).map(|s| s.1)
    }

    pub(crate) fn streamed_file_ids(&self) -> impl Iterator<Item = usize> + '_ {
        self.streams.iter().map(|s| s.value().file_id)
    }
}

#[derive(Clone, Copy)]
enum PartialReads {
    Never,
    Always,
    UntilHashFailure,
}

impl PartialReads {
    fn allowed(self, streams: &TorrentStreams) -> bool {
        match self {
            Self::Never => false,
            Self::Always => true,
            Self::UntilHashFailure => !streams.hash_failed.load(Ordering::Acquire),
        }
    }
}

pub struct FileStream {
    torrent: ManagedTorrentHandle,
    in_memory: bool,
    partial_reads: PartialReads,
    metadata: Arc<TorrentMetadata>,
    streams: Arc<TorrentStreams>,
    stream_id: usize,
    file_id: usize,
    position: u64,

    // file params
    file_len: u64,
    file_torrent_abs_offset: u64,

    _blocking_permit: OwnedSemaphorePermit,
}

macro_rules! map_io_err {
    ($e:expr) => {
        $e.map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))
    };
}

macro_rules! poll_try_io {
    ($e:expr) => {{
        let e = map_io_err!($e);
        match e {
            Ok(r) => r,
            Err(e) => {
                debug!("stream error {e:#}");
                return Poll::Ready(Err(e));
            }
        }
    }};
}

impl AsyncRead for FileStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        tbuf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        // if the file is over, return 0
        if self.position == self.file_len {
            debug!(
                stream_id = self.stream_id,
                file_id = self.file_id,
                "stream completed, EOF"
            );
            return Poll::Ready(Ok(()));
        }

        let current = poll_try_io!(
            self.metadata
                .lengths()
                .compute_current_piece(self.position, self.file_torrent_abs_offset)
                .context("invalid position")
        );

        // if the piece is not there, register to wake when it is
        // check if we have the piece for real
        // Keep availability validation and storage access inside
        // the same state-lock scope. Progressive eviction must
        // acquire the corresponding exclusive state lock.
        let buf = tbuf.initialize_unfilled();
        let file_remaining = self.file_len - self.position;

        let bytes_to_read: usize = poll_try_io!(
            (buf.len() as u64)
                .min(current.piece_remaining as u64)
                .min(file_remaining)
                .try_into()
        );

        if bytes_to_read == 0 {
            return Poll::Ready(Ok(()));
        }

        let mut count = bytes_to_read;
        let mut partial_header = false;
        let start = Instant::now();

        let mut read = || {
            self.torrent.with_state(|state| {
                let mut read_available = |chunks: &crate::chunk_tracker::ChunkTracker,
                                          files: &dyn TorrentStorage,
                                          responsive: bool|
                 -> anyhow::Result<bool> {
                    if !chunks.is_piece_have(current.id) {
                        count = if responsive {
                            count.min(chunks.readable_prefix(&current))
                        } else {
                            0
                        };
                        partial_header = self.position == 0
                            && count as u64 == self.file_len
                            && matches!(self.partial_reads, PartialReads::UntilHashFailure);
                    }
                    if count == 0 {
                        self.streams
                            .register_waker(self.stream_id, cx.waker().clone());

                        return Ok(false);
                    }

                    files.pread_exact(self.file_id, self.position, &mut buf[..count])?;

                    Ok(true)
                };

                match state {
                    crate::ManagedTorrentState::Paused(paused) => {
                        read_available(&paused.chunk_tracker, &*paused.files, false)
                    }
                    crate::ManagedTorrentState::Live(live) => {
                        let guard = live.lock_read("stream_verified_piece");

                        let responsive = self.partial_reads.allowed(&self.streams);
                        read_available(guard.get_chunks()?, &*live.files, responsive)
                    }
                    state => anyhow::bail!("cannot read torrent in state {}", state.name()),
                }
            })
        };
        let have = poll_try_io!(if self.in_memory {
            read()
        } else {
            self.torrent.shared.spawner.block_in_place(read)
        });

        if !have {
            return Poll::Pending;
        }

        // A short probe (e.g. Range: bytes=0-1) ends before the player
        // opens its real stream. Record the piece before advancing to EOF.
        if partial_header && let Some(live) = self.torrent.live() {
            live.retain_partial_header(current.id);
        }

        trace!(
            buflen = count,
            stream_id = self.stream_id,
            file_id = self.file_id,
            read_time = ?start.elapsed(),
            "will write bytes"
        );

        self.as_mut().advance(count as u64);
        tbuf.advance(count);

        Poll::Ready(Ok(()))
    }
}

impl AsyncSeek for FileStream {
    fn start_seek(
        mut self: std::pin::Pin<&mut Self>,
        position: std::io::SeekFrom,
    ) -> std::io::Result<()> {
        let end_i64 = map_io_err!(TryInto::<i64>::try_into(self.file_len))?;
        let new_pos: i64 = match position {
            SeekFrom::Start(s) => map_io_err!(s.try_into())?,
            SeekFrom::End(e) => map_io_err!(TryInto::<i64>::try_into(self.file_len))? + e,
            SeekFrom::Current(o) => map_io_err!(TryInto::<i64>::try_into(self.position))? + o,
        };

        if new_pos < 0 || new_pos > end_i64 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                anyhow::anyhow!("invalid seek"),
            ));
        }

        self.as_mut().set_position(map_io_err!(new_pos.try_into())?);
        debug!(stream_id = self.stream_id, position = self.position, "seek");
        Ok(())
    }

    fn poll_complete(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> Poll<std::io::Result<u64>> {
        Poll::Ready(Ok(self.position))
    }
}

impl Drop for FileStream {
    fn drop(&mut self) {
        self.streams.drop_stream(self.stream_id);
        // A cancelled reader can be the last thing protecting a cached
        // piece needed for eviction by a different reader.
        if let Some(live) = self.torrent.live() {
            live.notify_progressive_reader_changed();
        }
    }
}

impl ManagedTorrent {
    fn with_storage_and_file<F, R>(
        &self,
        file_id: usize,
        f: F,
        metadata: &TorrentMetadata,
    ) -> anyhow::Result<R>
    where
        F: FnOnce(&dyn TorrentStorage, &FileInfo) -> R,
    {
        self.with_state(|s| {
            let files = match s {
                crate::ManagedTorrentState::Paused(p) => &*p.files,
                crate::ManagedTorrentState::Live(l) => &*l.files,
                s => anyhow::bail!("with_storage_and_file: invalid state: {}", s.name()),
            };
            let fi = metadata.file_infos.get(file_id).context("invalid file")?;
            Ok(f(files, fi))
        })
    }

    fn streams(&self) -> anyhow::Result<Arc<TorrentStreams>> {
        self.with_state(|s| match s {
            crate::ManagedTorrentState::Paused(p) => Ok(p.streams.clone()),
            crate::ManagedTorrentState::Live(l) => Ok(l.streams.clone()),
            s => anyhow::bail!("streams: invalid state {}", s.name()),
        })
    }

    fn maybe_reconnect_needed_peers_for_file(&self, file_id: usize) -> bool {
        // If we have the full file, don't bother.
        if self.is_file_finished(file_id) {
            return false;
        }
        self.with_state(|state| {
            if let crate::ManagedTorrentState::Live(l) = &state {
                l.reconnect_all_not_needed_peers();
            }
        });
        true
    }

    fn is_file_finished(&self, file_id: usize) -> bool {
        let metadata = self.metadata.load();
        let metadata = match metadata.as_ref() {
            Some(r) => r,
            None => return false,
        };
        // TODO: would be nice to remove locking
        self.with_chunk_tracker(|ct| ct.is_file_finished(&metadata.file_infos[file_id]))
            .unwrap_or(false)
    }

    pub async fn stream(self: Arc<Self>, file_id: usize) -> anyhow::Result<FileStream> {
        self.stream_with_read_ahead(file_id, PER_STREAM_BUF_DEFAULT)
            .await
    }

    /// Open a seekable file stream with a configurable read-ahead window.
    ///
    /// The window controls piece scheduling, not total memory usage.
    /// Complete pieces may extend beyond the requested byte window.
    pub async fn stream_with_read_ahead(
        self: Arc<Self>,
        file_id: usize,
        read_ahead_bytes: u64,
    ) -> anyhow::Result<FileStream> {
        self.stream_with_read_ahead_at(file_id, 0, read_ahead_bytes)
            .await
    }

    /// Register the actual initial position before any peer can schedule
    /// piece zero. This matters when serving a range with a one-piece cache.
    pub async fn stream_with_read_ahead_at(
        self: Arc<Self>,
        file_id: usize,
        position: u64,
        read_ahead_bytes: u64,
    ) -> anyhow::Result<FileStream> {
        self.stream_with_read_ahead_until(file_id, position, read_ahead_bytes, None)
            .await
    }

    /// Limit both reads and scheduling to an exclusive file-relative end.
    /// Keep this bound fixed as the reader advances through a closed HTTP range.
    pub async fn stream_with_read_ahead_until(
        self: Arc<Self>,
        file_id: usize,
        position: u64,
        read_ahead_bytes: u64,
        end: Option<u64>,
    ) -> anyhow::Result<FileStream> {
        anyhow::ensure!(read_ahead_bytes > 0, "read-ahead window must be positive");
        // Streams need live or paused state, so wait out the initial check
        // of existing data instead of failing while it runs.
        self.wait_until_initialized().await?;
        let metadata = self
            .metadata
            .load_full()
            .context("torrent metadata is not resolved")?;
        let (fd_len, fd_offset, in_memory) = self.with_storage_and_file(
            file_id,
            |files, fi| (fi.len, fi.offset_in_torrent, files.is_memory_backed()),
            &metadata,
        )?;
        let end = end.unwrap_or(fd_len);
        anyhow::ensure!(position <= end && end <= fd_len, "invalid stream range");
        let streams = self.streams()?;
        let blocking_permit = self.shared().spawner.semaphore().acquire_owned().await?;
        let s = FileStream {
            in_memory,
            partial_reads: PartialReads::Never,
            stream_id: streams.next_id(),
            streams: streams.clone(),
            file_id,
            position,

            file_len: end,
            file_torrent_abs_offset: fd_offset,
            _blocking_permit: blocking_permit,
            torrent: self,
            metadata,
        };
        s.torrent.maybe_reconnect_needed_peers_for_file(file_id);
        streams.streams.insert(
            s.stream_id,
            StreamState {
                read_ahead_bytes,
                partial_reads: PartialReads::Never,
                file_id,
                position,
                waker: None,
                file_len: end,
                file_abs_offset: fd_offset,
            },
        );

        if let Some(live) = s.torrent.live() {
            live.notify_progressive_reader_changed();
        }

        debug!(stream_id = s.stream_id, file_id, "started stream");

        Ok(s)
    }
}

impl FileStream {
    /// Allow this stream to consume written blocks before the piece hash
    /// becomes available. Other streams and peer uploads still await verification.
    pub fn enable_responsive_reads(&mut self) {
        self.enable_partial_reads(PartialReads::Always);
    }

    /// One failed piece disables the fallback on all current and future
    /// streams of this torrent. Explicit responsive mode stays independent.
    pub fn enable_responsive_reads_until_hash_failure(&mut self) {
        if !self.streams.hash_failed.load(Ordering::Acquire) {
            self.enable_partial_reads(PartialReads::UntilHashFailure);
        }
    }

    fn enable_partial_reads(&mut self, mode: PartialReads) {
        self.partial_reads = mode;
        self.streams
            .check_partial_reads
            .store(true, Ordering::Release);
        if let Some(mut stream) = self.streams.streams.get_mut(&self.stream_id) {
            stream.partial_reads = mode;
        }
    }

    pub fn position(&self) -> u64 {
        self.position
    }

    fn advance(&mut self, diff: u64) {
        self.set_position(self.position + diff)
    }

    fn set_position(&mut self, new_pos: u64) {
        self.position = new_pos;
        let lengths = self.metadata.lengths();
        let changed = {
            let mut stream = self.streams.streams.get_mut(&self.stream_id).unwrap();
            let old = stream.window(lengths);
            stream.position = new_pos;
            old != stream.window(lengths)
        };
        // A short read inside the same piece usually changes neither end
        // of the queue. Avoid waking all connected peers in that case.
        if changed && let Some(live) = self.torrent.live() {
            live.notify_progressive_reader_changed();
        }
    }

    pub fn len(&self) -> u64 {
        self.file_len
    }
}

#[cfg(test)]
mod progressive_read_ahead_tests {
    use super::*;

    const PIECE: u64 = 256 * 1024;
    const TOTAL: u64 = 128 * 1024 * 1024;

    fn state(position: u64, window: u64) -> StreamState {
        StreamState {
            read_ahead_bytes: window,
            partial_reads: PartialReads::Never,
            file_id: 0,
            file_len: TOTAL,
            file_abs_offset: 0,
            position,
            waker: None,
        }
    }

    fn lengths() -> Lengths {
        Lengths::new(TOTAL, PIECE as u32).unwrap()
    }

    #[test]
    fn schedules_only_configured_window() {
        let lengths = lengths();
        let state = state(0, 4 * PIECE);

        let pieces: Vec<_> = state.queue(&lengths).map(|piece| piece.get()).collect();

        assert_eq!(pieces, vec![0, 1, 2, 3]);
    }

    #[test]
    fn seek_changes_scheduled_window() {
        let lengths = lengths();
        let state = state(100 * PIECE, 2 * PIECE);

        let pieces: Vec<_> = state.queue(&lengths).map(|piece| piece.get()).collect();

        assert_eq!(pieces, vec![100, 101]);
    }

    #[test]
    fn window_is_clamped_to_file_end() {
        let lengths = lengths();
        let state = state(TOTAL - PIECE, 32 * PIECE);

        let pieces: Vec<_> = state.queue(&lengths).map(|piece| piece.get()).collect();

        assert_eq!(pieces, vec![511]);
    }

    #[test]
    fn unaligned_window_includes_overlapping_pieces() {
        let lengths = lengths();
        let state = state(PIECE - 1, 2);

        let pieces: Vec<_> = state.queue(&lengths).map(|piece| piece.get()).collect();

        assert_eq!(pieces, vec![0, 1]);
    }

    #[test]
    fn eof_schedules_no_pieces() {
        let lengths = lengths();

        assert_eq!(state(TOTAL, PIECE).queue(&lengths).count(), 0);

        assert_eq!(state(TOTAL + PIECE, PIECE).queue(&lengths).count(), 0);
    }

    #[test]
    fn unaligned_file_eof_schedules_no_pieces() {
        let lengths = lengths();

        let mut state = state(100, PIECE);
        state.file_abs_offset = 17;
        state.file_len = 100;

        assert_eq!(state.queue(&lengths).count(), 0);
    }

    #[test]
    fn large_window_does_not_overflow() {
        let lengths = lengths();
        let state = state(PIECE, u64::MAX);

        assert_eq!(state.queue(&lengths).count(), 511);
    }

    #[test]
    fn preserves_original_default_window() {
        let lengths = lengths();

        let state = state(0, PER_STREAM_BUF_DEFAULT);

        assert_eq!(state.queue(&lengths).count(), 128);
    }
}
