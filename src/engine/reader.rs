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
use librqbit::{FileStream, ManagedTorrent, Session};
use parking_lot::Mutex;
use serde::Serialize;
use tokio::{
    io::AsyncReadExt,
    sync::{OwnedSemaphorePermit, Semaphore},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use super::{cache::Cache, peers::PeerHistory};
use crate::{config::Settings, metainfo::File};

// Each piece in the lookahead window participates in priority and eviction
// checks. Bound that work even for a large disk cache with tiny pieces.
const MAX_AHEAD_PIECES: u64 = 1024;
const SMART_START_WAIT: Duration = Duration::from_secs(1);

fn read_ahead_bytes(capacity: u64, piece_length: u64, percent: u32) -> u64 {
    (capacity * u64::from(percent) / 100).clamp(1, piece_length * MAX_AHEAD_PIECES)
}

pub(super) struct ReaderLimits {
    max_playback: usize,
    playback: Arc<Semaphore>,
    preload: Arc<Semaphore>,
}

impl ReaderLimits {
    pub fn new(max_readers: u16) -> Arc<Self> {
        let max_playback = usize::from(max_readers);
        let playback = Arc::new(Semaphore::new(max_playback));
        // On the router a preload consumes one of the same two reader slots.
        let preload = if crate::ROUTER_LITE {
            playback.clone()
        } else {
            Arc::new(Semaphore::new((max_playback / 2).max(8)))
        };
        Arc::new(Self {
            max_playback,
            playback,
            preload,
        })
    }

    // Every FileStream holds a blocking-I/O permit until it closes. Keep
    // at least a quarter available for peers, even with parked preloads.
    pub fn io_slots(&self) -> usize {
        if crate::ROUTER_LITE {
            return self.max_playback + 4;
        }
        (self.max_playback * 2).max(32)
    }

    pub fn active(&self) -> usize {
        self.max_playback - self.playback.available_permits()
    }

    fn torrent_slots(&self, capacity: u64, total: u64, piece_length: u64) -> usize {
        // A partial cache needs room for at least one piece per reader.
        // Preserve the usual eight slots on small installations.
        let limit = if crate::ROUTER_LITE {
            self.max_playback
        } else {
            (self.max_playback / 2).max(8)
        };
        if capacity == total {
            return limit;
        }
        (capacity / piece_length).clamp(1, limit as u64) as usize
    }

    fn reserve(&self, background: bool) -> Result<OwnedSemaphorePermit> {
        let pool = if background {
            &self.preload
        } else {
            &self.playback
        };
        pool.clone()
            .try_acquire_owned()
            .context(super::READER_LIMIT)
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
        let readers = limits.torrent_slots(cache.capacity, cache.total, cache.piece_length);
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
            slots: Arc::new(Semaphore::new(readers)),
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
        self.playback_reader(file, offset, length, Vec::new(), false)
            .await
    }

    pub(crate) async fn playback_reader(
        self: &Arc<Self>,
        file: &File,
        offset: u64,
        length: u64,
        mut parked: Vec<Reader>,
        smart_start: bool,
    ) -> Result<Reader> {
        // Even a one-piece cache can hand off its slot. Keep the old streams
        // registered until the new window protects overlapping partial pieces.
        let handoff = parked
            .first_mut()
            .filter(|reader| Arc::ptr_eq(self, &reader.live));
        let ahead = self.read_ahead.min(length.max(1));
        let mut reader = self
            .open(file, offset, length, ahead, false, handoff)
            .await?;
        drop(parked);
        reader.smart_start = smart_start && !self.responsive;
        Ok(reader)
    }

    pub async fn park(self: &Arc<Self>, file: &File, offset: u64, length: u64) -> Result<Reader> {
        self.open(file, offset, length, length, true, None).await
    }

    async fn open(
        self: &Arc<Self>,
        file: &File,
        offset: u64,
        length: u64,
        ahead: u64,
        background: bool,
        mut handoff: Option<&mut Reader>,
    ) -> Result<Reader> {
        ensure!(
            offset <= file.length && length <= file.length - offset,
            "invalid reader range"
        );
        // A cancelled preload or seek can still own the last permit until
        // its task runs again. Give it a chance to release the stream.
        // A one-piece Lite cache serializes probes for the head and tail.
        // Give a short probe time to finish without queuing a whole film.
        let wait = if crate::ROUTER_LITE
            && self.cache.capacity < self.cache.total
            && self.cache.capacity / self.cache.piece_length == 1
            && self.limits.max_playback > 1
        {
            Duration::from_secs(4)
        } else {
            Duration::from_millis(500)
        };
        let slot = match handoff
            .as_deref_mut()
            .and_then(|reader| reader.slot.split(1))
        {
            Some(slot) => slot,
            None => timeout(wait, self.slots.clone().acquire_owned())
                .await
                .context(super::TORRENT_READER_LIMIT)??,
        };
        // Lite uses a shared server semaphore. Transfer its permit too so
        // playback can start even when the preload occupies the last slot.
        let server_slot = match handoff {
            Some(reader) if crate::ROUTER_LITE => {
                reader.server_slot.split(1).context(super::READER_LIMIT)?
            }
            _ => self.limits.reserve(background)?,
        };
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
            smart_start: false,
            slot,
            server_slot,
        })
    }
}

/// Dropping an HTTP body drops this reader and unregisters its scheduling window.
pub struct Reader {
    id: u64,
    live: Arc<Live>,
    stream: Box<FileStream>,
    position: u64,
    remaining: u64,
    ahead: u64,
    smart_start: bool,
    slot: OwnedSemaphorePermit,
    server_slot: OwnedSemaphorePermit,
}

impl Reader {
    pub(crate) fn has_partial_data(&self) -> bool {
        self.live
            .cache
            .has_partial_in(self.position, self.remaining)
    }

    pub async fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.remaining.min(buf.len() as u64) as usize;
        if n == 0 {
            return Ok(0);
        }
        let read = async {
            let buf = &mut buf[..n];
            if self.smart_start {
                if let Ok(result) = timeout(SMART_START_WAIT, self.stream.read(buf)).await {
                    return result;
                }
                // A cancelled AsyncReadExt::read has not consumed any bytes.
                // Switch this reader only, without restarting its I/O timeout.
                self.smart_start = false;
                self.stream.enable_responsive_reads_until_hash_failure();
            }
            self.stream.read(buf).await
        };
        let count = tokio::select! {
            biased;
            _ = self.live.cancel.cancelled() => return Err(io::Error::other("torrent closed")),
            result = timeout(self.live.timeout, read) => result??,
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
    #[cfg(not(feature = "router-lite"))]
    fn playback_and_preload_leave_io_capacity_for_peers() -> Result<()> {
        for (limit, preload, io) in [(1, 8, 32), (16, 8, 32), (48, 24, 96), (128, 64, 256)] {
            let limits = ReaderLimits::new(limit);
            assert_eq!(limits.io_slots(), io);
            let parked = (0..preload)
                .map(|_| limits.reserve(true))
                .collect::<Result<Vec<_>>>()?;
            assert!(limits.reserve(true).is_err());
            assert_eq!(limits.active(), 0);

            let playing = (0..limit)
                .map(|_| limits.reserve(false))
                .collect::<Result<Vec<_>>>()?;
            assert!(limits.reserve(false).is_err());
            assert_eq!(limits.active(), playing.len());
            assert!(playing.len() + parked.len() <= io * 3 / 4);
            drop(playing);
            assert_eq!(limits.active(), 0);
            assert!(limits.reserve(false).is_ok());
        }
        Ok(())
    }

    #[test]
    #[cfg(not(feature = "router-lite"))]
    fn shared_torrent_scales_only_when_its_cache_can_hold_the_readers() {
        let standard = ReaderLimits::new(16);
        assert_eq!(standard.torrent_slots(64 * MIB, 128 * MIB, MIB), 8);
        let larger = ReaderLimits::new(48);
        assert_eq!(larger.torrent_slots(128 * MIB, 256 * MIB, MIB), 24);
        assert_eq!(larger.torrent_slots(128 * MIB, 256 * MIB, 16 * MIB), 8);
        assert_eq!(larger.torrent_slots(MIB, MIB, 2 * MIB), 24);
    }

    #[cfg(feature = "router-lite")]
    #[test]
    fn lite_preloads_and_ranges_use_the_same_budget() -> Result<()> {
        let limits = ReaderLimits::new(2);
        assert_eq!(limits.io_slots(), 6);
        assert_eq!(limits.torrent_slots(8 * MIB, 32 * MIB, MIB), 2);
        assert_eq!(limits.torrent_slots(8 * MIB, 32 * MIB, 8 * MIB), 1);
        let preload = limits.reserve(true)?;
        let playback = limits.reserve(false)?;
        assert_eq!(limits.active(), 2);
        assert!(limits.reserve(false).is_err());
        assert!(limits.reserve(true).is_err());
        drop(preload);
        assert!(limits.reserve(false).is_ok());
        drop(playback);
        assert_eq!(limits.active(), 0);
        Ok(())
    }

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
