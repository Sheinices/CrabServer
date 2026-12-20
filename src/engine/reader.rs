use std::{
    collections::BTreeMap,
    io,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use librqbit::{ManagedTorrent, Session};
use parking_lot::Mutex;
use serde::Serialize;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::{OwnedSemaphorePermit, Semaphore},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use super::{cache::Cache, peers::PeerHistory};
use crate::{config::Settings, metainfo::File};

// librqbit holds a blocking-I/O permit for the lifetime of every FileStream.
// Leave headroom for peer I/O even when multiple clients park preloads.
pub(super) const IO_SLOTS: usize = 32;

// Each piece in the lookahead window participates in priority and eviction
// checks. Bound that work even for a large disk cache with tiny pieces.
const MAX_AHEAD_PIECES: u64 = 1024;

fn read_ahead_bytes(capacity: u64, piece_length: u64, percent: u32) -> u64 {
    (capacity * u64::from(percent) / 100).clamp(1, piece_length * MAX_AHEAD_PIECES)
}

pub(super) struct ReaderLimits {
    playback: Arc<Semaphore>,
    preload: Arc<Semaphore>,
}

impl ReaderLimits {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            playback: Arc::new(Semaphore::new(IO_SLOTS / 2)),
            preload: Arc::new(Semaphore::new(IO_SLOTS / 4)),
        })
    }

    fn reserve(&self, background: bool) -> Result<OwnedSemaphorePermit> {
        let pool = if background {
            &self.preload
        } else {
            &self.playback
        };
        pool.clone()
            .try_acquire_owned()
            .context("server reader limit reached")
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ReaderState {
    pub start: u64,
    pub end: u64,
    pub reader: u64,
    #[serde(skip)]
    pub(crate) background: bool,
    #[serde(skip)]
    pub(crate) position: u64,
    #[serde(skip)]
    pub(crate) window_end: u64,
}

pub struct Live {
    pub cache: Arc<Cache>,
    pub handle: Arc<ManagedTorrent>,
    session: Arc<Session>,
    cancel: CancellationToken,
    timeout: Duration,
    positions: Mutex<BTreeMap<u64, ReaderState>>,
    next_id: AtomicU64,
    slots: Arc<Semaphore>,
    limits: Arc<ReaderLimits>,
    peer_history: Arc<PeerHistory>,
    read_ahead: u64,
    responsive: bool,
}

impl Live {
    pub(super) fn new(
        session: Arc<Session>,
        handle: Arc<ManagedTorrent>,
        cache: Arc<Cache>,
        limits: Arc<ReaderLimits>,
        peer_history: Arc<PeerHistory>,
        settings: &Settings,
        cancel: CancellationToken,
    ) -> Arc<Self> {
        let pieces = (cache.capacity / cache.piece_length).max(1);
        let readers = if cache.capacity == cache.total {
            8
        } else {
            pieces.clamp(1, 8)
        };
        let read_ahead = read_ahead_bytes(
            cache.capacity,
            cache.piece_length,
            settings.reader_read_a_head,
        );
        Arc::new(Self {
            session,
            handle,
            cache,
            cancel,
            timeout: settings.timeout(),
            positions: Mutex::new(BTreeMap::new()),
            next_id: AtomicU64::new(1),
            slots: Arc::new(Semaphore::new(readers as usize)),
            limits,
            peer_history,
            read_ahead,
            responsive: settings.responsive_mode,
        })
    }

    pub fn readers(&self) -> Vec<ReaderState> {
        let mut readers: Vec<_> = self.positions.lock().values().cloned().collect();
        // PRISMA uses Readers[0] for the current playback buffer.
        readers.sort_by_key(|r| r.background);
        readers
    }

    pub fn playback_pieces(&self) -> u64 {
        self.positions
            .lock()
            .values()
            .filter(|r| !r.background)
            .map(|r| r.end.saturating_sub(r.reader))
            .sum()
    }

    pub async fn close(&self) {
        if let Some(live) = self.handle.live() {
            self.peer_history.remember(
                self.handle.info_hash().as_string(),
                live.preferred_peers(),
                std::time::Instant::now(),
            );
        }
        self.cancel.cancel();
        if let Err(error) = self.session.delete(self.handle.id().into(), false).await {
            tracing::warn!(%error, "cannot close torrent");
        }
        self.cache.close();
    }

    pub async fn reader(self: &Arc<Self>, file: &File, offset: u64, length: u64) -> Result<Reader> {
        let ahead = self.read_ahead.min(length.max(1));
        self.open(file, offset, length, ahead, false).await
    }

    pub async fn park(self: &Arc<Self>, file: &File, offset: u64, length: u64) -> Result<Reader> {
        self.open(file, offset, length, length, true).await
    }

    async fn open(
        self: &Arc<Self>,
        file: &File,
        offset: u64,
        length: u64,
        ahead: u64,
        background: bool,
    ) -> Result<Reader> {
        ensure!(
            offset <= file.length && length <= file.length - offset,
            "invalid reader range"
        );
        // A cancelled preload or seek can still own the last permit until
        // its task runs again. Give it a chance to release the stream.
        let slot = timeout(
            Duration::from_millis(500),
            self.slots.clone().acquire_owned(),
        )
        .await
        .context("all torrent readers are in use")??;
        let server_slot = self.limits.reserve(background)?;
        let mut stream = timeout(
            self.timeout,
            self.handle.clone().stream_with_read_ahead_until(
                file.engine_index,
                offset,
                ahead.max(1),
                Some(offset + length),
            ),
        )
        .await??;
        if self.responsive && !background {
            stream.enable_responsive_reads();
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let position = file.offset + offset;
        let piece = position / self.cache.piece_length;
        self.positions.lock().insert(
            id,
            ReaderState {
                start: piece,
                end: (position + ahead.min(length)).div_ceil(self.cache.piece_length),
                reader: piece,
                background,
                position,
                window_end: position + ahead.min(length),
            },
        );
        Ok(Reader {
            id,
            live: self.clone(),
            stream: Box::new(stream),
            position,
            remaining: length,
            ahead,
            _slot: slot,
            _server_slot: server_slot,
        })
    }
}

/// Dropping an HTTP body drops this reader and unregisters its scheduling window.
pub struct Reader {
    id: u64,
    live: Arc<Live>,
    stream: Box<dyn AsyncRead + Send + Unpin>,
    position: u64,
    remaining: u64,
    ahead: u64,
    _slot: OwnedSemaphorePermit,
    _server_slot: OwnedSemaphorePermit,
}

impl Reader {
    pub async fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.remaining.min(buf.len() as u64) as usize;
        if n == 0 {
            return Ok(0);
        }
        let count = tokio::select! {
            biased;
            _ = self.live.cancel.cancelled() => return Err(io::Error::other("torrent closed")),
            result = timeout(self.live.timeout, self.stream.read(&mut buf[..n])) => result??,
        };
        if count == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        self.position += count as u64;
        self.remaining -= count as u64;
        let piece_length = self.live.cache.piece_length;
        if let Some(state) = self.live.positions.lock().get_mut(&self.id) {
            state.position = self.position;
            state.reader = self.position / piece_length;
            state.start = state.reader;
            state.window_end = self.position + self.ahead.min(self.remaining);
            state.end = state.window_end.div_ceil(piece_length);
        }
        Ok(count)
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.live.positions.lock().remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::MIB;

    #[test]
    fn read_ahead_tracks_the_full_slider_range_with_a_piece_count_limit() {
        for percent in 5..=100 {
            assert_eq!(
                read_ahead_bytes(64 * MIB, 2 * MIB, percent),
                64 * MIB * u64::from(percent) / 100
            );
        }
        assert_eq!(read_ahead_bytes(32768 * MIB, 16384, 100), 16 * MIB);
    }
}
