// CrabServer's block scheduler for progressive torrents. See PATCH.md.
mod queue;
mod sources;
mod window;

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    ops::Range,
    sync::Arc,
    time::{Duration, Instant},
};

use librqbit_core::{
    constants::CHUNK_SIZE,
    lengths::{ChunkInfo, Lengths, ValidPieceIndex},
};

use super::{AtomicPeerCounters, PeerTx, TorrentStateLive, WriterRequest, peer::LivePeerState};
use crate::{Error, piece_tracker::PieceTracker, type_aliases::PeerHandle};
use queue::{Assignment, PeerQueue};

const RETRY_AFTER: Duration = Duration::from_millis(600);
const MIN_DUPLICATE_AGE: Duration = Duration::from_millis(60);
// Each speculative byte costs 20 unique bytes. No startup credit and
// no more than 16 full blocks in a burst, even after a long playback.
const DUPLICATE_COST: u64 = 20;
const MAX_CREDIT: u64 = 16 * CHUNK_SIZE as u64 * DUPLICATE_COST;

type Peers = HashMap<PeerHandle, PeerQueue>;

struct Block {
    chunk: ChunkInfo,
    first: Assignment,
    second: Option<Assignment>,
}

enum Rescue {
    Duplicate,
    Transfer,
}

impl Block {
    fn response(&self, addr: PeerHandle) -> Option<(&Assignment, Option<&Assignment>)> {
        if self.first.sent_to(addr) {
            return Some((&self.first, self.second.as_ref()));
        }
        let second = self.second.as_ref().filter(|other| other.sent_to(addr))?;
        Some((second, Some(&self.first)))
    }

    fn cancel(&self, peers: &mut Peers) {
        for request in std::iter::once(&self.first).chain(&self.second) {
            peers
                .get_mut(&request.peer)
                .unwrap()
                .cancel(self.chunk, request);
        }
    }

    fn rescue(&self, addr: PeerHandle, now: Instant, peers: &Peers, credit: u64) -> Option<Rescue> {
        let latest = self.second.as_ref().unwrap_or(&self.first);
        if self.first.peer == addr || latest.peer == addr {
            return None;
        }
        let age = now.duration_since(latest.sent);
        let owner_eta = peers[&latest.peer].estimate();
        let timeout = owner_eta.map_or(RETRY_AFTER, |eta| {
            eta.saturating_mul(3)
                .clamp(RETRY_AFTER, Duration::from_secs(4))
        });
        if age >= timeout {
            // Recover even when both copies stalled, or the torrent hasn't
            // earned enough credit yet. Retire both previous requests.
            return Some(Rescue::Transfer);
        }
        if self.second.is_some()
            || age < MIN_DUPLICATE_AGE
            || credit < u64::from(self.chunk.size) * DUPLICATE_COST
        {
            return None;
        }
        let eta = peers[&addr].estimate()?;
        if eta < age && eta < owner_eta.unwrap_or(RETRY_AFTER) {
            return Some(Rescue::Duplicate);
        }
        None
    }
}

struct Contribution {
    peer: Arc<AtomicPeerCounters>,
    address: Option<PeerHandle>,
    bytes: u64,
    first_request: Instant,
    last_reply: Instant,
}

#[derive(Default)]
pub(super) struct Contributors(Vec<Contribution>);

impl Contributors {
    fn add(
        &mut self,
        peer: &Arc<AtomicPeerCounters>,
        address: Option<PeerHandle>,
        bytes: u32,
        sent: Instant,
        received: Instant,
    ) {
        if let Some(entry) = self.0.iter_mut().find(|c| Arc::ptr_eq(&c.peer, peer)) {
            // Counters can survive a reconnect. Never keep a return address
            // for a sample that includes data from an incoming connection.
            if entry.address != address {
                entry.address = None;
            }
            entry.bytes += u64::from(bytes);
            entry.first_request = entry.first_request.min(sent);
            entry.last_reply = received;
        } else {
            self.0.push(Contribution {
                peer: peer.clone(),
                address,
                bytes: u64::from(bytes),
                first_request: sent,
                last_reply: received,
            });
        }
    }

    pub(super) fn mixed(&self) -> bool {
        self.0.len() > 1
    }

    /// Attribute verified bytes to their sources. Count the completed
    /// piece once, at the peer that delivered its final block.
    pub(super) fn publish(self, last: &Arc<AtomicPeerCounters>, elapsed: Duration) {
        for entry in self.0 {
            if Arc::ptr_eq(last, &entry.peer) {
                entry.peer.on_piece_completed(entry.bytes, elapsed);
            } else {
                entry
                    .peer
                    .downloaded_and_checked_bytes
                    .fetch_add(entry.bytes, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }
}

/// Allocate records only for outstanding requests. A claimed block is
/// removed before I/O and never revisited by the monotonically moving cursor.
#[derive(Default)]
struct Piece {
    next: u32,
    retry: VecDeque<ChunkInfo>,
    pending: BTreeMap<u32, Block>,
    contributors: Contributors,
    exclusive: Option<PeerHandle>,
    retry_moved: bool,
}

impl Piece {
    fn next_chunk(&self, lengths: &Lengths, index: ValidPieceIndex) -> Option<ChunkInfo> {
        if let Some(chunk) = self.retry.front() {
            return Some(*chunk);
        }
        let size = lengths.chunk_size(index, self.next)?;
        lengths.chunk_info_from_received_data(index, self.next * CHUNK_SIZE, size)
    }

    fn assign(&mut self, chunk: ChunkInfo, first: Assignment) {
        if self.retry.pop_front().is_none() {
            self.next += 1;
        }
        self.pending.insert(
            chunk.chunk_index,
            Block {
                chunk,
                first,
                second: None,
            },
        );
    }

    fn pause(&mut self, peers: &mut Peers) {
        for block in std::mem::take(&mut self.pending).into_values() {
            block.cancel(peers);
            self.retry.push_back(block.chunk);
        }
    }

    /// Release storage and wire requests as one operation under the torrent lock.
    fn discard(
        &self,
        index: ValidPieceIndex,
        state: &TorrentStateLive,
        tracker: &mut PieceTracker,
        peers: &mut Peers,
    ) -> anyhow::Result<bool> {
        // Writers reacquire the torrent lock before dropping their read
        // guard. Never block on that lock in the opposite order.
        let Some(_guard) = state.per_piece_locks[index.get_usize()].try_write() else {
            return Ok(false);
        };
        state.discard_failed_progressive_piece(index)?;
        for block in self.pending.values() {
            block.cancel(peers);
        }
        tracker.abandon_piece(index);
        Ok(true)
    }

    /// Leave other sources and already written data alone. If a redundant
    /// request survives the disconnect it becomes the primary request.
    fn release(&mut self, addr: PeerHandle, mut peer: Option<&mut PeerQueue>) {
        if self.exclusive == Some(addr) {
            self.exclusive = None;
        }
        self.pending.retain(|_, block| {
            if block.first.peer == addr {
                if let Some(peer) = peer.as_deref_mut() {
                    peer.cancel(block.chunk, &block.first);
                }
                if let Some(other) = block.second.take() {
                    block.first = other;
                } else {
                    self.retry.push_back(block.chunk);
                    return false;
                }
            } else if let Some(other) = block.second.take_if(|other| other.peer == addr)
                && let Some(peer) = peer.as_deref_mut()
            {
                peer.cancel(block.chunk, &other);
            }
            true
        });
    }
}

/// All changes, including enqueueing wire messages, are serialized by the
/// torrent lock. Cancelling another peer never requires a second DashMap shard.
#[derive(Default)]
pub(super) struct StreamRequests {
    windows: Option<Vec<Range<u32>>>,
    pub(super) partial_header: Option<ValidPieceIndex>,
    peers: Peers,
    pieces: HashMap<ValidPieceIndex, Piece>,
    retry_alone: HashSet<ValidPieceIndex>,
    sources: sources::Sources,
    credit: u64,
    pub(super) prune_after_write: bool,
}

enum Fill {
    Full,
    Wait,
    Retry,
    RateLimit(u32),
}

struct Batch {
    addr: PeerHandle,
    now: Instant,
    slots: usize,
    allowance: u32,
    reserved_for_faster_peers: usize,
}

impl Batch {
    fn sent(&mut self, size: u32) -> bool {
        self.allowance -= size;
        self.slots -= 1;
        self.slots == 0
    }

    // An isolated retry can take seconds even if every individual block
    // beats its timeout. Only restart a small prefix, on a peer that has
    // delivered verified data and can finish twice as fast from scratch.
    fn retry_cost(
        &self,
        piece: &Piece,
        index: ValidPieceIndex,
        tracker: &PieceTracker,
        helper: &PeerQueue,
        counters: &AtomicPeerCounters,
    ) -> Option<u64> {
        if piece.exclusive? == self.addr || piece.retry_moved || self.allowance < CHUNK_SIZE {
            return None;
        }
        let started = tracker.get_inflight(index)?.started;
        let elapsed = self.now.saturating_duration_since(started);
        let blocks = tracker.chunks().get_lengths().chunks_per_piece(index);
        if elapsed < RETRY_AFTER || piece.next == 0 || piece.next > blocks / 4 {
            return None;
        }
        let eta = helper.estimate_retry(started, blocks)?;
        let remaining = (elapsed / piece.next).saturating_mul(blocks - piece.next);
        if eta.saturating_mul(2) >= remaining
            || counters
                .downloaded_and_checked_bytes
                .load(std::sync::atomic::Ordering::Relaxed)
                == 0
        {
            return None;
        }
        // Charge even outstanding requests to the existing duplicate budget.
        Some(u64::from(piece.next) * u64::from(CHUNK_SIZE) * DUPLICATE_COST)
    }

    fn fill_available(
        &mut self,
        piece: &mut Piece,
        index: ValidPieceIndex,
        peer: &mut PeerQueue,
        tracker: &PieceTracker,
    ) -> crate::Result<Option<Fill>> {
        if piece.exclusive.is_some_and(|owner| owner != self.addr) {
            return Ok(None);
        }

        let lengths = tracker.chunks().get_lengths();
        while let Some(chunk) = piece.next_chunk(lengths, index) {
            if self.reserved_for_faster_peers > 0
                && piece.exclusive.is_none()
                && piece.retry.is_empty()
            {
                let unassigned = (lengths.chunks_per_piece(index) - piece.next) as usize;
                if unassigned <= self.reserved_for_faster_peers {
                    self.reserved_for_faster_peers -= unassigned;
                    break;
                }
            }

            debug_assert!(!tracker.chunks().is_chunk_downloaded(&chunk));
            if self.allowance < chunk.size {
                return Ok(Some(Fill::RateLimit(chunk.size)));
            }
            let assignment = peer.send(self.addr, chunk, self.now)?;
            piece.assign(chunk, assignment);
            if self.sent(chunk.size) {
                return Ok(Some(Fill::Full));
            }
        }
        Ok(None)
    }

    fn rescue(
        &mut self,
        piece: &mut Piece,
        peers: &mut Peers,
        credit: &mut u64,
        waiting: Option<u32>,
    ) -> crate::Result<Option<Fill>> {
        let range = waiting.map_or(0..=u32::MAX, |index| index..=index);
        for (_, block) in piece.pending.range_mut(range) {
            let Some(action) = block.rescue(self.addr, self.now, peers, *credit) else {
                continue;
            };
            if (waiting.is_some() || piece.exclusive.is_some())
                && matches!(action, Rescue::Duplicate)
            {
                continue;
            }
            let size = block.chunk.size;
            if self.allowance < size {
                return Ok(Some(Fill::RateLimit(size)));
            }
            let helper = peers.get_mut(&self.addr).unwrap();
            let request = helper.send(self.addr, block.chunk, self.now)?;
            match action {
                Rescue::Transfer => {
                    block.cancel(peers);
                    block.first = request;
                    block.second = None;
                    piece.exclusive = None;
                }
                Rescue::Duplicate => {
                    *credit -= u64::from(size) * DUPLICATE_COST;
                    block.second = Some(request);
                }
            }
            if self.sent(size) {
                return Ok(Some(Fill::Full));
            }
        }
        Ok(None)
    }
}

/// A second reader may need an index while a stalled connection holds
/// every slot. As a last resort, preempt the most distant unfinished
/// lookahead, protecting the head of every window (including overlaps).
fn admit(
    state: &TorrentStateLive,
    tracker: &mut PieceTracker,
    pieces: &mut HashMap<ValidPieceIndex, Piece>,
    peers: &mut Peers,
    index: ValidPieceIndex,
    current: bool,
) -> anyhow::Result<bool> {
    if tracker.has_progressive_capacity() && state.admit_progressive_piece(tracker, index)? {
        return Ok(true);
    }
    if !current {
        return Ok(false);
    }
    let windows = state.streams.windows(&state.lengths);
    let farthest = pieces
        .keys()
        .filter_map(|&candidate| {
            let id = candidate.get();
            let distance = windows
                .iter()
                .filter(|window| window.contains(&id))
                .map(|window| id - window.start)
                .min()?;
            (distance > 0).then_some((candidate, distance))
        })
        .max_by_key(|(_, distance)| *distance);
    let Some((victim, _)) = farthest else {
        return Ok(false);
    };
    if !pieces[&victim].discard(victim, state, tracker, peers)? {
        return Ok(false);
    }
    pieces.remove(&victim);
    state.admit_progressive_piece(tracker, index)
}

/// Visit every reader's current piece before any reader's lookahead.
/// Return the preceding range in that reader's window with each piece.
fn priorities<'a>(
    windows: &'a mut [Range<u32>],
    lengths: &'a Lengths,
) -> impl Iterator<Item = (ValidPieceIndex, Range<usize>)> + 'a {
    if windows.len() > 1 {
        use rand::seq::SliceRandom;
        windows.shuffle(&mut rand::rng());
    }
    let windows: &[Range<u32>] = windows;
    let depth = windows.iter().map(Range::len).max().unwrap_or_default();
    (0..depth).flat_map(move |offset| {
        windows.iter().filter_map(move |window| {
            let index = lengths.validate_piece_index(window.clone().nth(offset)?)?;
            Some((index, window.start as usize..index.get_usize()))
        })
    })
}

impl StreamRequests {
    pub(super) fn verified(&mut self, contributors: &Contributors) {
        let now = Instant::now();
        for entry in &contributors.0 {
            if let Some(addr) = entry.address {
                let elapsed = entry.last_reply.duration_since(entry.first_request);
                self.sources.verified(addr, entry.bytes, elapsed, now);
            }
        }
    }

    pub(super) fn preferred_peers(&self) -> Vec<PeerHandle> {
        self.sources.preferred(Instant::now())
    }

    pub(super) fn take_retry_priority(&mut self, addr: PeerHandle) -> bool {
        self.sources.take_retry(addr, Instant::now())
    }

    fn fill(
        &mut self,
        handler: &super::PeerHandler,
        tracker: &mut PieceTracker,
        live: &LivePeerState,
        limit: usize,
        allowance: u32,
    ) -> crate::Result<Fill> {
        let state = &handler.state;
        let addr = handler.addr;
        let peer = self
            .peers
            .entry(addr)
            .or_insert_with(|| PeerQueue::new(live, handler.incoming));
        let slots = peer.slots(limit, live.seeder);
        if slots == 0 {
            return Ok(Fill::Full);
        }

        // A recently active seed can finish nearby blocks while a slower
        // connection starts lookahead. Never rely on an unknown bitfield.
        let now = Instant::now();
        let reserved_for_faster_peers = peer
            .estimate()
            .filter(|eta| *eta >= MIN_DUPLICATE_AGE)
            .and_then(|eta| self.peers.values().map(|p| p.blocks_before(now, eta)).max())
            .unwrap_or_default();
        let mut batch = Batch {
            addr,
            now,
            slots,
            allowance,
            reserved_for_faster_peers,
        };
        let lengths = &state.lengths;
        let mut blocked = false;
        let windows = self
            .windows
            .get_or_insert_with(|| state.streams.windows(lengths));
        for (index, preceding) in priorities(windows, lengths) {
            if !live.bitfield.get(index.get_usize()).is_some_and(|bit| *bit) {
                continue;
            }
            if tracker.needs_reservation(index) {
                let current = preceding.is_empty();
                if blocked && !current {
                    continue;
                }
                match admit(
                    state,
                    tracker,
                    &mut self.pieces,
                    &mut self.peers,
                    index,
                    current,
                ) {
                    Ok(true) => {}
                    Ok(false) => {
                        blocked = true;
                        continue;
                    }
                    Err(error) => {
                        tracing::error!(%error, "progressive storage admission failed");
                        return Ok(Fill::Retry);
                    }
                }
                tracker.reserve_piece(index, addr);
                self.pieces.insert(
                    index,
                    Piece {
                        exclusive: self.retry_alone.remove(&index).then_some(addr),
                        ..Default::default()
                    },
                );
            }
            let Some(piece) = self.pieces.get_mut(&index) else {
                // Already verified or currently being hashed.
                continue;
            };

            if piece.exclusive.is_some()
                && let Some(cost) =
                    batch.retry_cost(piece, index, tracker, &self.peers[&addr], &handler.counters)
                && cost <= self.credit
                && tracker.chunks().get_have_pieces().as_slice()[preceding.clone()].all()
                && piece
                    .discard(index, state, tracker, &mut self.peers)
                    .map_err(Error::Anyhow)?
            {
                self.credit -= cost;
                let admission = state.admit_progressive_piece(tracker, index);
                if !matches!(admission, Ok(true)) {
                    self.pieces.remove(&index);
                    self.retry_alone.insert(index);
                    if let Err(error) = admission {
                        tracing::error!(%error, "progressive retry admission failed");
                    }
                    return Ok(Fill::Retry);
                }
                tracker.reserve_piece(index, addr);
                *piece = Piece {
                    exclusive: Some(addr),
                    retry_moved: true,
                    ..Default::default()
                };
            }

            // A large piece may have thousands of unassigned blocks. If a
            // player is waiting for one overdue block, transfer that request
            // first. Speculative duplicates still wait for spare capacity.
            if preceding.is_empty()
                && self.peers.len() > 1
                && !piece.pending.is_empty()
                && let Some(chunk) = state.streams.waiting_start_block(index, lengths)
                && let Some(result) =
                    batch.rescue(piece, &mut self.peers, &mut self.credit, Some(chunk))?
            {
                return Ok(result);
            }
            let peer = self.peers.get_mut(&addr).unwrap();
            if let Some(result) = batch.fill_available(piece, index, peer, tracker)? {
                return Ok(result);
            }

            // A parked preload never advances its read offset. Once the
            // prefix is verified, the first gap can stall the entire player
            // handoff. Rescue that gap without preempting other readers.
            if self.peers.len() > 1
                && !piece.pending.is_empty()
                && tracker.chunks().get_have_pieces().as_slice()[preceding].all()
                && let Some(result) =
                    batch.rescue(piece, &mut self.peers, &mut self.credit, None)?
            {
                return Ok(result);
            }
        }

        if self.pieces.is_empty() || self.peers.len() == 1 || self.partial_header.is_some() {
            Ok(Fill::Wait)
        } else {
            Ok(Fill::Retry)
        }
    }

    /// Race two replies under one lock. The winner alone proceeds to storage.
    pub(super) fn claim(
        &mut self,
        addr: PeerHandle,
        chunk: ChunkInfo,
        counters: &Arc<AtomicPeerCounters>,
    ) -> anyhow::Result<bool> {
        let Some(peer) = self.peers.get_mut(&addr) else {
            anyhow::bail!("unrequested stream block from {addr}");
        };
        if let Some(piece) = self.pieces.get_mut(&chunk.piece_index)
            && let Some(block) = piece.pending.get(&chunk.chunk_index)
            && let Some((winner, loser)) = block.response(addr)
        {
            let address = peer.dialable.then_some(addr);
            let received = peer.received(winner);
            piece
                .contributors
                .add(counters, address, chunk.size, winner.sent, received);
            if let Some(loser) = loser {
                self.peers
                    .get_mut(&loser.peer)
                    .unwrap()
                    .cancel(chunk, loser);
            }
            piece.pending.remove(&chunk.chunk_index);
            self.credit = (self.credit + u64::from(chunk.size)).min(MAX_CREDIT);
            return Ok(true);
        }
        if peer.was_cancelled(chunk) {
            return Ok(false);
        }
        anyhow::bail!("unrequested stream block {chunk:?} from {addr}");
    }

    pub(super) fn completed(&mut self, index: ValidPieceIndex) -> Contributors {
        let piece = self
            .pieces
            .remove(&index)
            .expect("reserved streaming piece");
        debug_assert!(piece.pending.is_empty());
        debug_assert!(piece.retry.is_empty());
        piece.contributors
    }

    pub(super) fn retry_from_one_peer(&mut self, index: ValidPieceIndex) {
        self.retry_alone.insert(index);
    }

    pub(super) fn idle_after_reply(&self, addr: PeerHandle) -> bool {
        self.peers
            .get(&addr)
            .is_some_and(PeerQueue::idle_after_reply)
    }

    pub(super) fn release_peer(&mut self, addr: PeerHandle, disconnected: bool) {
        if disconnected {
            self.peers.remove(&addr);
        } else if let Some(peer) = self.peers.get_mut(&addr) {
            peer.choked();
        }
        for piece in self.pieces.values_mut() {
            piece.release(addr, self.peers.get_mut(&addr));
        }
    }

    /// Check the union of playback, index and parked preload windows.
    pub(super) fn prune(&mut self, state: &TorrentStateLive, tracker: &mut PieceTracker) {
        self.prune_after_write = false;
        let windows = self.windows.insert(state.streams.windows(&state.lengths));
        // While idle, retain at most the single piece used for a header probe.
        // The next window takes precedence even with a one-piece cache.
        if windows.iter().any(|window| !window.is_empty()) {
            self.partial_header = None;
        }
        let wanted = |index: &ValidPieceIndex| windows.iter().any(|w| w.contains(&index.get()));
        self.retry_alone.retain(wanted);
        self.pieces.retain(|index, piece| {
            if wanted(index) {
                return true;
            }
            if self.partial_header == Some(*index) {
                piece.pause(&mut self.peers);
                return true;
            }
            match piece.discard(*index, state, tracker, &mut self.peers) {
                Ok(true) => false,
                Ok(false) => {
                    self.prune_after_write = true;
                    true
                }
                Err(error) => {
                    tracing::error!(%error, "cannot release unused storage");
                    true
                }
            }
        });
    }
}

impl super::PeerHandler {
    /// Wait for rate-limit tokens outside both locks. Once available,
    /// reevaluate demand rather than sending the pre-seek request.
    pub(super) async fn request_stream_blocks(&self) -> crate::Result<()> {
        let slots = self.request_slots_changed().ok_or(Error::PeerTaskDead)?;
        let limited = self.state.ratelimits.get_download_bps().is_some()
            || self
                .state
                .torrent()
                .session
                .upgrade()
                .is_some_and(|s| s.ratelimits.get_download_bps().is_some());
        let mut allowance = if limited { 0 } else { u32::MAX };

        loop {
            let slot = slots.notified();
            let changed = self.state.new_pieces_notify.notified();
            let limit = {
                let flow = self.lock_flow_control("stream request limit");
                if flow.i_am_choked {
                    0
                } else {
                    flow.request_window
                }
            };
            if limit == 0 {
                slot.await;
                return Ok(());
            }

            let result = self
                .state
                .peers
                .with_live(self.addr, |live| {
                    let mut state = self.state.lock_write("schedule stream blocks");
                    let super::TorrentStateLocked {
                        pieces,
                        stream_requests,
                        ..
                    } = &mut **state;
                    let tracker = pieces.as_mut().ok_or(Error::ChunkTrackerEmpty)?;
                    stream_requests.fill(self, tracker, live, limit, allowance)
                })
                .ok_or(Error::PeerTaskDead)??;

            match result {
                Fill::Full => slot.await,
                Fill::RateLimit(bytes) => {
                    let len = std::num::NonZeroU32::new(bytes).unwrap();
                    self.state.ratelimits.prepare_for_download(len).await?;
                    if let Some(session) = self.state.torrent().session.upgrade() {
                        session.ratelimits.prepare_for_download(len).await?;
                    }
                    allowance = bytes;
                    continue;
                }
                Fill::Retry | Fill::Wait => {
                    let delay = if matches!(result, Fill::Retry) {
                        MIN_DUPLICATE_AGE
                    } else {
                        Duration::from_secs(5)
                    };
                    tokio::select! {
                        _ = slot => {}
                        _ = changed => {}
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
            }
            return Ok(());
        }
    }
}
