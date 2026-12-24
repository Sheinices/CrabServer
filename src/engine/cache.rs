mod disk;

use std::{
    collections::{BTreeMap, HashSet},
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
    sync::Arc,
    time::Instant,
};

use anyhow::{Context, Result, ensure};
use librqbit::{
    ManagedTorrentShared, TorrentMetadata,
    storage::{BoxStorageFactory, StorageFactory, StorageFactoryExt, TorrentStorage},
};
use librqbit_core::lengths::ValidPieceIndex;
use memmap2::MmapMut;
use parking_lot::Mutex;
use serde::Serialize;
use tokio::sync::{Notify, OwnedSemaphorePermit};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct PieceState {
    pub id: u32,
    pub length: u64,
    pub size: u64,
    pub completed: bool,
    pub priority: u8,
}

/// Bounded even when a large disk cache contains thousands of small pieces.
#[derive(Serialize)]
pub(crate) struct PieceMap {
    piece_size: u64,
    piece_count: u64,
    group_size: u64,
    capacity: u64,
    reserved: u64,
    verified: u64,
    groups: Vec<Group>,
}

impl PieceMap {
    pub(crate) fn coverage(&self) -> impl Iterator<Item = (u32, u32, u64)> {
        self.groups.iter().enumerate().map(|(index, group)| {
            let remaining = self.piece_count - index as u64 * self.group_size;
            (group.ready, group.pending, remaining.min(self.group_size))
        })
    }
}

#[derive(Default, Clone, Copy, Serialize)]
struct Group {
    ready: u32,
    pending: u32,
}

struct Piece {
    state: PieceState,
    start: u64,
    touched: Instant,
}

enum Backing {
    Memory(MmapMut),
    Disk { file: File, data_start: u64 },
}

#[derive(Default)]
struct Slots {
    pieces: BTreeMap<u32, Piece>,
    backing: Option<Backing>,
    free: Vec<u64>,
    next: u64,
    reserved: u64,
    budget: Option<OwnedSemaphorePermit>,
}

impl Slots {
    /// All regular slots have the same size. If there is spare space after
    /// the last slot, the final (short) torrent piece can use it directly.
    fn allocate(&mut self, length: u64, piece: u64, capacity: u64) -> Result<u64> {
        let start = if length <= capacity % piece {
            capacity - capacity % piece
        } else if let Some(start) = self.free.pop() {
            start
        } else {
            let start = self.next;
            ensure!(start + piece <= capacity, "cache slot overflow");
            self.next += piece;
            // Anonymous pages are already zero on their first use.
            return Ok(start);
        };
        if let Some(Backing::Memory(bytes)) = &mut self.backing {
            bytes[start as usize..(start + length) as usize].fill(0);
        }
        Ok(start)
    }
}

pub struct Cache {
    pub capacity: u64,
    pub piece_length: u64,
    pub total: u64,
    in_memory: bool,
    slots: Mutex<Slots>,
    pub changed: Notify,
}

impl Cache {
    pub fn new(
        capacity: u64,
        piece_length: u64,
        total: u64,
        disk: Option<File>,
        budget: Option<OwnedSemaphorePermit>,
    ) -> Result<Arc<Self>> {
        ensure!(piece_length > 0 && total > 0, "invalid piece geometry");
        ensure!(
            capacity >= piece_length.min(total),
            "CacheSize is smaller than one piece"
        );
        let capacity = capacity.min(total);
        // Keep payloads out of the general-purpose heap. One anonymous
        // mapping per live torrent permits lazy page allocation and returns
        // all pages to the OS when closed, independent of allocator caching.
        let backing = match disk {
            Some(file) => Backing::Disk {
                file,
                data_start: 0,
            },
            None => Backing::Memory(MmapMut::map_anon(usize::try_from(capacity)?)?),
        };
        Ok(Arc::new(Self {
            capacity,
            piece_length,
            total,
            in_memory: matches!(backing, Backing::Memory(_)),
            slots: Mutex::new(Slots {
                backing: Some(backing),
                budget,
                ..Default::default()
            }),
            changed: Notify::new(),
        }))
    }

    /// Peers finishing old requests can retain storage handles after delete.
    /// Free the payload before returning permits and forbid new reservations
    /// under the same lock used for every piece access.
    pub fn close(&self) {
        let mut slots = self.slots.lock();
        if let Err(error) = slots.save_disk_index(self.piece_length) {
            tracing::warn!(%error, "cannot save disk cache index");
        }
        slots.pieces.clear();
        slots.free = Vec::new();
        slots.backing.take();
        slots.reserved = 0;
        slots.budget.take();
        self.changed.notify_waiters();
    }

    pub fn snapshot(&self) -> (u64, BTreeMap<u32, PieceState>) {
        let slots = self.slots.lock();
        let pieces = slots
            .pieces
            .iter()
            .map(|(id, p)| (*id, p.state.clone()))
            .collect();
        (slots.reserved, pieces)
    }

    /// Ordered, half-open byte ranges relative to a single file. Never bridge a
    /// hole to save space: a missing piece is exactly where a seek would wait.
    pub(crate) fn file_ranges(&self, offset: u64, length: u64) -> (Vec<[u64; 2]>, bool) {
        const LIMIT: usize = 256;
        if length == 0 || offset >= self.total {
            return (Vec::new(), false);
        }
        let end = offset.saturating_add(length).min(self.total);
        let first = (offset / self.piece_length) as u32;
        let mut ranges: Vec<[u64; 2]> = Vec::new();
        let slots = self.slots.lock();
        for (&id, piece) in slots.pieces.range(first..) {
            let start = u64::from(id) * self.piece_length;
            if start >= end {
                break;
            }
            if !piece.state.completed {
                continue;
            }
            let left = start.saturating_sub(offset);
            let right = (start + piece.state.length).min(end) - offset;
            if let Some(last) = ranges.last_mut()
                && last[1] == left
            {
                last[1] = right;
            } else if ranges.len() < LIMIT {
                ranges.push([left, right]);
            } else {
                return (ranges, true);
            }
        }
        (ranges, false)
    }

    pub(crate) fn piece_map(&self) -> PieceMap {
        const MAX_GROUPS: u64 = 512;
        let piece_count = self.total.div_ceil(self.piece_length);
        let group_size = piece_count.div_ceil(MAX_GROUPS);
        let mut groups = vec![Group::default(); piece_count.div_ceil(group_size) as usize];
        let mut verified = 0;
        let slots = self.slots.lock();
        for piece in slots.pieces.values() {
            let group = &mut groups[(u64::from(piece.state.id) / group_size) as usize];
            if piece.state.completed {
                group.ready += 1;
                verified += piece.state.length;
            } else {
                group.pending += 1;
            }
        }
        PieceMap {
            piece_size: self.piece_length,
            piece_count,
            group_size,
            capacity: self.capacity,
            reserved: slots.reserved,
            verified,
            groups,
        }
    }

    /// Only count bytes the next read can consume before the first gap.
    pub(crate) fn buffered_ahead(&self, offset: u64, end: u64) -> u64 {
        let slots = self.slots.lock();
        let mut next = offset;
        while next < end.min(self.total) {
            let id = (next / self.piece_length) as u32;
            let Some(piece) = slots.pieces.get(&id) else {
                break;
            };
            if !piece.state.completed {
                break;
            }
            next = (u64::from(id) * self.piece_length + piece.state.length).min(end);
        }
        next - offset
    }

    pub fn filled(&self) -> u64 {
        self.slots.lock().reserved
    }

    pub(super) fn has_partial_in(&self, offset: u64, length: u64) -> bool {
        let end = offset.saturating_add(length);
        self.slots.lock().pieces.values().any(|piece| {
            let state = &piece.state;
            let start = u64::from(state.id) * self.piece_length;
            !state.completed && state.size > 0 && start < end && start + state.length > offset
        })
    }

    pub fn verified_in(&self, offset: u64, length: u64) -> u64 {
        let end = offset.saturating_add(length).min(self.total);
        let slots = self.slots.lock();
        slots
            .pieces
            .values()
            .filter(|p| p.state.completed)
            .map(|p| {
                let start = u64::from(p.state.id) * self.piece_length;
                end.min(start + p.state.length)
                    .saturating_sub(offset.max(start))
            })
            .sum()
    }

    fn admit(&self, id: u32) -> Result<bool> {
        let mut slots = self.slots.lock();
        ensure!(slots.backing.is_some(), "piece cache closed");
        if slots.pieces.contains_key(&id) {
            return Ok(true);
        }
        let offset = u64::from(id) * self.piece_length;
        ensure!(offset < self.total, "piece out of bounds");
        let length = self.piece_length.min(self.total - offset);
        if slots.reserved + length > self.capacity {
            return Ok(false);
        }
        let start = slots.allocate(length, self.piece_length, self.capacity)?;
        let state = PieceState {
            id,
            length,
            size: 0,
            completed: false,
            priority: 1,
        };
        slots.pieces.insert(
            id,
            Piece {
                state,
                start,
                touched: Instant::now(),
            },
        );
        slots.reserved += length;
        Ok(true)
    }

    fn release(&self, id: u32, verified: bool) {
        let mut slots = self.slots.lock();
        if slots
            .pieces
            .get(&id)
            .is_some_and(|p| p.state.completed == verified)
            && let Some(piece) = slots.pieces.remove(&id)
        {
            slots.reserved -= piece.state.length;
            // The final fractional slot is addressed directly, never
            // offered as a regular slot to the next full-length piece.
            if piece.start + self.piece_length <= self.capacity {
                slots.free.push(piece.start);
            }
        }
    }

    fn complete(&self, id: u32) -> Result<()> {
        let mut slots = self.slots.lock();
        let piece = slots.pieces.get_mut(&id).context("unreserved piece")?;
        piece.state.completed = true;
        piece.state.size = piece.state.length;
        piece.state.priority = 0;
        piece.touched = Instant::now();
        self.changed.notify_waiters();
        Ok(())
    }

    // One peer block, hash read or HTTP read is always contained in one piece.
    fn access(
        &self,
        offset: u64,
        size: usize,
        op: impl FnOnce(&mut PieceState, &mut Backing, u64) -> Result<()>,
    ) -> Result<()> {
        if size == 0 {
            return Ok(());
        }
        let id = u32::try_from(offset / self.piece_length)?;
        let within = offset % self.piece_length;
        let mut slots = self.slots.lock();
        let Slots {
            pieces, backing, ..
        } = &mut *slots;
        let backing = backing.as_mut().context("piece cache closed")?;
        let piece = pieces.get_mut(&id).context("piece is not in the cache")?;
        ensure!(
            within + size as u64 <= piece.state.length,
            "block runs past piece end"
        );
        op(&mut piece.state, backing, piece.start + within)?;
        if piece.state.completed {
            piece.touched = Instant::now();
        }
        Ok(())
    }

    fn eviction_candidate(&self, protected: &HashSet<u32>) -> Option<u32> {
        // Consult only resident pieces. Repeated reads of container headers
        // and indexes should keep those pieces hot across HLS requests.
        self.slots
            .lock()
            .pieces
            .values()
            .filter(|p| p.state.completed && !protected.contains(&p.state.id))
            .min_by_key(|p| p.touched)
            .map(|p| p.state.id)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.access(offset, buf.len(), |_, backing, position| {
            match backing {
                Backing::Memory(bytes) => {
                    let start = position as usize;
                    buf.copy_from_slice(&bytes[start..start + buf.len()]);
                }
                Backing::Disk { file, data_start } => {
                    file.seek(SeekFrom::Start(*data_start + position))?;
                    file.read_exact(buf)?;
                }
            }
            Ok(())
        })
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        self.access(offset, buf.len(), |state, backing, position| {
            ensure!(!state.completed, "cannot overwrite a verified piece");
            match backing {
                Backing::Memory(bytes) => {
                    let start = position as usize;
                    bytes[start..start + buf.len()].copy_from_slice(buf);
                }
                Backing::Disk { file, data_start } => {
                    file.seek(SeekFrom::Start(*data_start + position))?;
                    file.write_all(buf)?;
                }
            }
            state.size = (state.size + buf.len() as u64).min(state.length);
            Ok(())
        })
    }
}

#[derive(Clone)]
pub struct Factory(pub Arc<Cache>);

impl StorageFactory for Factory {
    type Storage = Storage;

    fn create(&self, _: &ManagedTorrentShared, metadata: &TorrentMetadata) -> Result<Storage> {
        let files = metadata
            .file_infos
            .iter()
            .map(|f| (f.offset_in_torrent, f.len))
            .collect();
        Ok(Storage {
            cache: self.0.clone(),
            files,
        })
    }

    fn clone_box(&self) -> BoxStorageFactory {
        self.clone().boxed()
    }
}

#[derive(Clone)]
pub struct Storage {
    cache: Arc<Cache>,
    files: Arc<[(u64, u64)]>,
}

impl Storage {
    fn absolute(&self, file: usize, offset: u64, size: usize) -> Result<u64> {
        let &(start, length) = self.files.get(file).context("unknown file")?;
        ensure!(
            offset <= length && size as u64 <= length - offset,
            "file offset out of bounds"
        );
        Ok(start + offset)
    }
}

impl TorrentStorage for Storage {
    fn is_memory_backed(&self) -> bool {
        self.cache.in_memory
    }

    fn restored_pieces(&self) -> Vec<u32> {
        self.cache
            .slots
            .lock()
            .pieces
            .values()
            .filter(|piece| piece.state.completed)
            .map(|piece| piece.state.id)
            .collect()
    }

    fn requires_piece_admission(&self) -> bool {
        true
    }

    fn try_admit_piece(&self, piece: ValidPieceIndex) -> Result<bool> {
        self.cache.admit(piece.get())
    }

    fn discard_incomplete_piece(&self, piece: ValidPieceIndex) -> Result<()> {
        self.cache.release(piece.get(), false);
        Ok(())
    }

    fn supports_piece_eviction(&self) -> bool {
        true
    }

    fn supports_progressive_upload(&self) -> bool {
        true
    }

    fn eviction_candidate(&self, protected: &HashSet<u32>) -> Option<u32> {
        self.cache.eviction_candidate(protected)
    }

    fn evict_piece(&self, piece: ValidPieceIndex) -> Result<()> {
        self.cache.release(piece.get(), true);
        Ok(())
    }

    fn on_piece_completed(&self, piece: ValidPieceIndex) -> Result<()> {
        self.cache.complete(piece.get())
    }

    fn init(&mut self, _: &ManagedTorrentShared, _: &TorrentMetadata) -> Result<()> {
        Ok(())
    }

    fn pread_exact(&self, file: usize, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.cache
            .read_at(self.absolute(file, offset, buf.len())?, buf)
    }

    fn pwrite_all(&self, file: usize, offset: u64, buf: &[u8]) -> Result<()> {
        self.cache
            .write_at(self.absolute(file, offset, buf.len())?, buf)
    }

    fn take(&self) -> Result<Box<dyn TorrentStorage>> {
        Ok(Box::new(self.clone()))
    }

    fn remove_file(&self, _: usize, _: &Path) -> Result<()> {
        Ok(())
    }

    fn remove_directory_if_empty(&self, _: &Path) -> Result<()> {
        Ok(())
    }

    fn ensure_file_length(&self, _: usize, _: u64) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_ranges_clip_edges_and_preserve_unverified_gaps() -> Result<()> {
        let cache = Cache::new(22, 4, 22, None, None)?;
        for id in 0..6 {
            assert!(cache.admit(id)?);
            if id != 3 {
                cache.complete(id)?;
            }
        }
        assert_eq!(cache.file_ranges(5, 13), (vec![[0, 7], [11, 13]], false));
        assert_eq!(cache.file_ranges(19, 3), (vec![[0, 3]], false));
        assert_eq!(cache.file_ranges(11, 0), (vec![], false));
        cache.complete(3)?;
        assert_eq!(cache.file_ranges(5, 13), (vec![[0, 13]], false));
        cache.release(2, true);
        assert_eq!(cache.file_ranges(5, 13), (vec![[0, 3], [7, 13]], false));
        Ok(())
    }

    #[test]
    fn fragmented_cache_is_bounded_without_filling_gaps() -> Result<()> {
        let cache = Cache::new(2048, 4, 4096, None, None)?;
        for id in (0..1024).step_by(2) {
            assert!(cache.admit(id)?);
            cache.complete(id)?;
        }
        let (ranges, truncated) = cache.file_ranges(0, 4096);
        assert!(truncated);
        assert_eq!(ranges.len(), 256);
        assert_eq!(ranges.last(), Some(&[2040, 2044]));
        Ok(())
    }

    #[test]
    fn map_groups_large_torrents_and_counts_only_verified_bytes() -> Result<()> {
        let cache = Cache::new(32, 4, 4098, None, None)?;
        for id in [0, 1, 2, 1024] {
            assert!(cache.admit(id)?);
            if id != 1 {
                cache.complete(id)?;
            }
        }

        let map = cache.piece_map();
        assert_eq!(
            (map.piece_count, map.group_size, map.groups.len()),
            (1025, 3, 342)
        );
        assert_eq!((map.capacity, map.reserved, map.verified), (32, 14, 10));
        assert_eq!((map.groups[0].ready, map.groups[0].pending), (2, 1));
        assert_eq!(map.groups.last().unwrap().ready, 1);
        assert_eq!(cache.buffered_ahead(1, 12), 3);
        assert_eq!(cache.buffered_ahead(5, 10), 0);
        assert_eq!(cache.buffered_ahead(4097, 4100), 1);

        cache.complete(1)?;
        assert_eq!(cache.buffered_ahead(1, 10), 9);
        cache.release(0, true);
        assert_eq!(cache.piece_map().verified, 10);
        assert_eq!(cache.buffered_ahead(1, 10), 0);
        Ok(())
    }

    #[test]
    fn memory_and_disk_enforce_admission_and_reuse() -> Result<()> {
        for disk in [None, Some(tempfile::tempfile()?)] {
            let cache = Cache::new(8, 4, 14, disk, None)?;
            assert!(cache.admit(0)? && cache.admit(0)? && cache.admit(1)?);
            assert!(!cache.admit(2)?);
            cache.write_at(0, b"abcd")?;
            cache.complete(0)?;
            cache.release(0, false);
            assert_eq!(cache.verified_in(1, 4), 3);
            cache.release(1, false);
            assert!(cache.admit(2)?);
            assert!(cache.read_at(4, &mut [0]).is_err());
            cache.release(0, true);
            assert!(cache.admit(3)?);
            cache.write_at(12, b"XY")?;
            let mut out = [0; 2];
            cache.read_at(12, &mut out)?;
            assert_eq!(&out, b"XY");
            assert!(cache.write_at(13, b"long").is_err());
            assert_eq!(cache.filled(), 6);
            assert!(cache.admit(4).is_err());
        }
        Ok(())
    }

    #[test]
    fn reused_buffers_respect_capacity_and_close_rejects_late_writes() -> Result<()> {
        let cache = Cache::new(8, 4, 14, None, None)?;
        assert!(cache.admit(0)? && cache.admit(1)?);
        cache.write_at(0, b"abcd")?;
        cache.release(0, false);
        assert_eq!(cache.slots.lock().free.len(), 1);
        assert!(cache.admit(2)?);
        let mut bytes = [1; 4];
        cache.read_at(8, &mut bytes)?;
        assert_eq!(bytes, [0; 4]);
        cache.release(2, false);
        assert!(cache.admit(3)?);
        assert!(cache.slots.lock().free.is_empty());
        cache.close();
        assert_eq!(cache.filled(), 0);
        assert!(cache.admit(0).is_err());
        assert!(cache.write_at(4, b"data").is_err());
        Ok(())
    }

    #[test]
    fn full_disk_cache_can_receive_the_short_last_piece_first() -> Result<()> {
        let cache = Cache::new(14, 4, 14, Some(tempfile::tempfile()?), None)?;
        for id in (0..4).rev() {
            assert!(cache.admit(id)?);
            cache.write_at(u64::from(id) * 4, &[id as u8; 2])?;
            cache.complete(id)?;
        }
        let mut bytes = [0; 2];
        cache.read_at(12, &mut bytes)?;
        assert_eq!(bytes, [3, 3]);
        assert_eq!(cache.filled(), 14);
        Ok(())
    }

    #[test]
    fn fractional_slot_never_overlaps_a_reused_piece() -> Result<()> {
        for disk in [None, Some(tempfile::tempfile()?)] {
            let cache = Cache::new(10, 4, 18, disk, None)?;
            for id in [4, 0, 1] {
                assert!(cache.admit(id)?);
            }
            cache.write_at(16, b"xy")?;
            cache.complete(4)?;
            assert!(!cache.admit(2)?);
            for id in 0..50 {
                let old = id % 4;
                let next = (id + 2) % 4;
                cache.release(old, false);
                assert!(cache.admit(next)?);
                cache.write_at(u64::from(next) * 4, &[next as u8; 4])?;
                let mut tail = [0; 2];
                cache.read_at(16, &mut tail)?;
                assert_eq!(&tail, b"xy");
                assert_eq!(cache.filled(), 10);
            }
            cache.release(4, true);
            assert!(!cache.admit(0)?);
            assert!(cache.admit(4)?);
            cache.close();
            assert!(cache.slots.lock().backing.is_none());
        }
        Ok(())
    }

    #[test]
    fn maps_two_files_sharing_one_piece() -> Result<()> {
        let cache = Cache::new(8, 8, 8, None, None)?;
        cache.admit(0)?;
        let files = Storage {
            cache: cache.clone(),
            files: Arc::new([(0, 3), (3, 5)]),
        };
        files.pwrite_all(0, 0, b"abc")?;
        files.pwrite_all(1, 0, b"defgh")?;
        let mut data = [0; 8];
        cache.read_at(0, &mut data)?;
        assert_eq!(&data, b"abcdefgh");
        assert!(files.pread_exact(0, 2, &mut [0; 2]).is_err());
        Ok(())
    }
}
