// CrabServer's per-connection streaming queue. See PATCH.md.
use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};

use librqbit_core::lengths::ChunkInfo;
use peer_binary_protocol::{Message, Request};
use tokio::sync::Notify;

use super::{LivePeerState, PeerHandle, PeerTx, WriterRequest, window::Window};
use crate::{Error, peer_connection::RequestTicket, stream_connect::ConnectionKind};

// Two full CrabServer windows. Only a matching late reply uses up a slot.
const LATE_REPLIES: usize = 512;

fn request(chunk: ChunkInfo) -> Request {
    Request::new(chunk.piece_index.get(), chunk.offset, chunk.size)
}

pub(super) struct Assignment {
    pub(super) peer: PeerHandle,
    pub(super) sent: Instant,
    ticket: RequestTicket,
}

pub(super) struct PeerQueue {
    pub(super) dialable: bool,
    tx: PeerTx,
    slots: Arc<Notify>,
    negotiated: usize,
    seeder: bool,
    last_reply: Option<Instant>,
    pending: usize,
    cancelled: VecDeque<ChunkInfo>,
    window: Window,
}

impl PeerQueue {
    pub(super) fn new(live: &LivePeerState, incoming: bool) -> Self {
        Self {
            dialable: !incoming && !matches!(live.connection_kind, ConnectionKind::WebRtc),
            tx: live.tx.clone(),
            slots: live.request_slots_changed(),
            negotiated: 0,
            seeder: live.seeder,
            last_reply: None,
            pending: 0,
            cancelled: VecDeque::new(),
            window: Window::default(),
        }
    }

    pub(super) fn slots(&mut self, limit: usize, seeder: bool) -> usize {
        self.seeder = seeder;
        self.negotiated = limit;
        self.window.limit(limit).saturating_sub(self.pending)
    }

    pub(super) fn idle_after_reply(&self) -> bool {
        self.last_reply.is_some() && self.pending == 0
    }

    pub(super) fn estimate(&self) -> Option<Duration> {
        self.window.estimate(self.pending)
    }

    pub(super) fn estimate_retry(&self, since: Instant, blocks: u32) -> Option<Duration> {
        if self.last_reply? < since {
            return None;
        }
        // Window::estimate includes the next block as well as the queue.
        self.window.estimate(self.pending + blocks as usize - 1)
    }

    pub(super) fn blocks_before(&self, now: Instant, deadline: Duration) -> usize {
        // Only a recently productive seed is known to have every piece.
        // A stale speed sample must never keep another peer from helping.
        if self.seeder
            && self
                .last_reply
                .is_some_and(|last| now.duration_since(last) < Duration::from_millis(150))
        {
            return self.window.blocks_before(deadline, self.pending);
        }
        0
    }

    pub(super) fn choked(&mut self) {
        self.last_reply = None;
    }

    pub(super) fn send(
        &mut self,
        peer: PeerHandle,
        chunk: ChunkInfo,
        sent: Instant,
    ) -> crate::Result<Assignment> {
        let ticket = RequestTicket::new();
        self.tx
            .send(WriterRequest::Request(request(chunk), Some(ticket.clone())))
            .map_err(|_| Error::PeerTaskDead)?;
        self.pending += 1;
        Ok(Assignment { peer, sent, ticket })
    }

    fn release_slot(&mut self, cancelled: bool) {
        self.pending -= 1;
        if self.pending == 0 {
            self.window.idle();
        }
        // On very fast links let a few slots drain together. The writer
        // can then serialize a batch instead of waking for every 16 KiB.
        let limit = self.window.limit(self.negotiated);
        let refill = if limit >= 64 { (limit / 8).min(16) } else { 1 };
        if cancelled || self.pending + refill <= limit {
            self.slots.notify_waiters();
        }
    }

    pub(super) fn received(&mut self, assignment: &Assignment) -> Instant {
        let now = Instant::now();
        self.last_reply = Some(now);
        self.window.observe(assignment.sent, now);
        self.release_slot(false);
        now
    }

    pub(super) fn was_cancelled(&mut self, chunk: ChunkInfo) -> bool {
        if let Some(at) = self.cancelled.iter().position(|c| *c == chunk) {
            self.cancelled.remove(at);
            return true;
        }
        false
    }

    pub(super) fn cancel(&mut self, chunk: ChunkInfo, assignment: &Assignment) {
        if !assignment.ticket.take() {
            let _ = self
                .tx
                .send(WriterRequest::Message(Message::Cancel(request(chunk))));
            if self.cancelled.len() == LATE_REPLIES {
                self.cancelled.pop_front();
            }
            self.cancelled.push_back(chunk);
        }
        self.release_slot(true);
    }
}

impl Assignment {
    pub(super) fn sent_to(&self, peer: PeerHandle) -> bool {
        self.peer == peer && !self.ticket.queued()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream_connect::ConnectionKind;
    use librqbit_core::{constants::CHUNK_SIZE, lengths::Lengths};
    use tokio::sync::mpsc::unbounded_channel;

    #[test]
    fn only_a_request_committed_by_the_writer_needs_a_wire_cancel() {
        let (tx, mut rx) = unbounded_channel();
        let live = LivePeerState::new(Default::default(), tx, false, ConnectionKind::Tcp);
        let mut peer = PeerQueue::new(&live, false);
        let addr = "127.0.0.1:8081".parse().unwrap();
        let lengths = Lengths::new(65536, 65536).unwrap();
        let index = lengths.validate_piece_index(0).unwrap();
        let chunk = lengths
            .chunk_info_from_received_data(index, 0, CHUNK_SIZE)
            .unwrap();
        let different = lengths
            .chunk_info_from_received_data(index, CHUNK_SIZE, CHUNK_SIZE)
            .unwrap();

        let queued = peer.send(addr, chunk, Instant::now()).unwrap();
        peer.cancel(chunk, &queued);
        let WriterRequest::Request(_, Some(ticket)) = rx.try_recv().unwrap() else {
            panic!("expected a queued stream request");
        };
        assert!(!ticket.take());
        assert!(rx.try_recv().is_err());
        assert!(!peer.was_cancelled(chunk));

        let sent = peer.send(addr, chunk, Instant::now()).unwrap();
        let WriterRequest::Request(_, Some(ticket)) = rx.try_recv().unwrap() else {
            panic!("expected a second request");
        };
        assert!(ticket.take());
        peer.cancel(chunk, &sent);
        assert!(matches!(
            rx.try_recv(),
            Ok(WriterRequest::Message(Message::Cancel(_)))
        ));
        assert!(!peer.was_cancelled(different));
        assert!(peer.was_cancelled(chunk));
        assert!(!peer.was_cancelled(chunk));
        assert_eq!(peer.pending, 0);
    }
}
