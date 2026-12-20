// CrabServer's progressive request window. See PATCH.md.
use std::time::{Duration, Instant};

const INITIAL_BLOCKS: usize = 8;
const SAMPLE_BLOCKS: u32 = 4;
const QUEUE_MARGIN: Duration = Duration::from_millis(15);

/// Estimate the bandwidth-delay product in blocks. The first response of
/// a burst measures latency. Only consecutive responses measure drain rate,
/// so a paused reader cannot turn a fast peer into a slow one.
pub(super) struct Window {
    blocks: usize,
    latency: Option<Duration>,
    interval: Option<Duration>,
    sample: Option<Instant>,
    replies: u32,
}

impl Default for Window {
    fn default() -> Self {
        Self {
            blocks: INITIAL_BLOCKS,
            latency: None,
            interval: None,
            sample: None,
            replies: 0,
        }
    }
}

impl Window {
    pub(super) fn limit(&self, negotiated: usize) -> usize {
        self.blocks.min(negotiated)
    }

    pub(super) fn idle(&mut self) {
        self.sample = None;
        self.replies = 0;
    }

    pub(super) fn observe(&mut self, sent: Instant, now: Instant) {
        let elapsed = now.saturating_duration_since(sent);
        let latency = self.latency.map_or(elapsed, |old| old.min(elapsed));
        self.latency = Some(latency);
        let Some(start) = self.sample else {
            self.sample = Some(now);
            return;
        };

        self.replies += 1;
        if self.replies < SAMPLE_BLOCKS {
            return;
        }
        self.sample = Some(now);
        self.replies = 0;
        let sample = (now.duration_since(start) / SAMPLE_BLOCKS).max(Duration::from_micros(1));
        let interval = self.interval.map_or(sample, |old| (old * 3 + sample) / 4);
        self.interval = Some(interval);

        let target = (latency + QUEUE_MARGIN)
            .as_micros()
            .div_ceil(interval.as_micros());
        // Grow quickly on LAN, but don't fill a remote queue on the
        // strength of one coalesced TCP read.
        let target = usize::try_from(target).unwrap_or(usize::MAX);
        self.blocks = target
            .saturating_add(1)
            .clamp(2, self.blocks.saturating_mul(2));
    }

    /// Time until the next request would finish behind an existing queue.
    pub(super) fn estimate(&self, queued: usize) -> Option<Duration> {
        let interval = self.interval?;
        let blocks = u32::try_from(queued).ok()?.checked_add(1)?;
        Some(self.latency?.max(interval.saturating_mul(blocks)))
    }

    pub(super) fn blocks_before(&self, deadline: Duration, queued: usize) -> usize {
        let (Some(eta), Some(interval)) = (self.estimate(queued), self.interval) else {
            return 0;
        };
        let available = deadline.saturating_sub(eta + QUEUE_MARGIN);
        (available.as_micros() / interval.as_micros()).min(64) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_latency_from_speed_and_ignores_a_pause() {
        let start = Instant::now();
        let mut slow = Window::default();
        let mut fast = Window::default();
        assert_eq!(fast.limit(256), 8);
        for burst in [start, start + Duration::from_secs(60)] {
            for block in 0..=32 {
                slow.observe(burst, burst + Duration::from_millis(110 + block * 31));
                fast.observe(burst, burst + Duration::from_micros(500 + block * 30));
            }
            assert_eq!(slow.limit(256), 6);
            assert_eq!(fast.limit(256), 256);
            assert_eq!(fast.limit(3), 3);
            assert_eq!(slow.blocks_before(Duration::from_millis(100), 0), 0);
            assert_eq!(fast.blocks_before(Duration::from_millis(100), 0), 64);
            slow.idle();
            fast.idle();
        }
    }
}
