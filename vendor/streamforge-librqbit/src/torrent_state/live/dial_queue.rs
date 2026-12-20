// Outgoing peers share one connection limit. See PATCH.md.
use std::{collections::VecDeque, net::SocketAddr, sync::Arc};

use parking_lot::Mutex;
use tokio::sync::{AcquireError, Notify, OwnedSemaphorePermit, Semaphore};

#[derive(Default)]
struct Pending {
    regular: VecDeque<SocketAddr>,
    preferred: VecDeque<SocketAddr>,
    last_preferred: bool,
}

impl Pending {
    fn is_empty(&self) -> bool {
        self.regular.is_empty() && self.preferred.is_empty()
    }

    fn pop(&mut self) -> SocketAddr {
        // Give discovery every other turn while both queues have work.
        if (!self.last_preferred || self.regular.is_empty())
            && let Some(addr) = self.preferred.pop_front()
        {
            self.last_preferred = true;
            return addr;
        }
        self.last_preferred = false;
        self.regular.pop_front().expect("nonempty dial queue")
    }
}

/// Only task_peer_adder consumes this queue. Wait for work before reserving
/// a slot, so an idle dialer never takes a permit from incoming connections.
#[derive(Default)]
pub(super) struct DialQueue {
    pending: Mutex<Pending>,
    ready: Notify,
}

impl DialQueue {
    pub(super) fn push(&self, addr: SocketAddr, preferred: bool) {
        let mut pending = self.pending.lock();
        let wake = pending.is_empty();
        if preferred {
            pending.preferred.push_back(addr);
        } else {
            pending.regular.push_back(addr);
        }
        drop(pending);
        if wake {
            self.ready.notify_one();
        }
    }

    pub(super) async fn next(
        &self,
        slots: &Arc<Semaphore>,
    ) -> Result<(SocketAddr, OwnedSemaphorePermit), AcquireError> {
        while self.pending.lock().is_empty() {
            self.ready.notified().await;
        }
        // A productive peer may finish its backoff while all slots are busy.
        let permit = slots.clone().acquire_owned().await?;
        Ok((self.pending.lock().pop(), permit))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rechecks_priority_when_a_slot_opens_without_starving_discovery() {
        let queue = DialQueue::default();
        let slots = Arc::new(Semaphore::new(1));
        let regular = ([127, 0, 0, 1], 1000).into();
        let fast = ([127, 0, 0, 1], 1001).into();
        let another = ([127, 0, 0, 1], 1002).into();

        let first = queue.next(&slots);
        tokio::pin!(first);
        assert!(futures::poll!(&mut first).is_pending());
        assert_eq!(slots.available_permits(), 1);
        let busy = slots.clone().try_acquire_owned().unwrap();
        queue.push(regular, false);
        assert!(futures::poll!(&mut first).is_pending());
        queue.push(fast, true);
        queue.push(another, true);
        drop(busy);

        let (addr, permit) = first.await.unwrap();
        assert_eq!(addr, fast);
        assert_eq!(slots.available_permits(), 0);
        drop(permit);
        assert_eq!(queue.next(&slots).await.unwrap().0, regular);
        assert_eq!(queue.next(&slots).await.unwrap().0, another);
    }
}
