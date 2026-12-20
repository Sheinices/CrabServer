// Rank only outgoing connections that supplied verified data. See PATCH.md.
use std::{
    cmp::Reverse,
    collections::HashMap,
    time::{Duration, Instant},
};

use super::PeerHandle;

const MIN_VERIFIED: u64 = 64 * 1024;
const MAX_SOURCES: usize = 128;
const MAX_PREFERRED: usize = 8;
const RECENT: Duration = Duration::from_secs(90);
const MAX_AGE: Duration = Duration::from_secs(15 * 60);

struct Source {
    verified: u64,
    bytes_per_second: u64,
    last: Instant,
    retried: bool,
}

#[derive(Default)]
pub(super) struct Sources(HashMap<PeerHandle, Source>);

impl Sources {
    pub(super) fn verified(
        &mut self,
        addr: PeerHandle,
        bytes: u64,
        elapsed: Duration,
        now: Instant,
    ) {
        // A short burst on a buffered socket is a poor speed estimate.
        // Measure the contributor's own requests, excluding idle playback.
        let millis = elapsed.as_millis().max(20);
        let rate = (u128::from(bytes) * 1000 / millis) as u64;
        if let Some(source) = self.0.get_mut(&addr) {
            if now.duration_since(source.last) <= RECENT {
                source.bytes_per_second = (3 * source.bytes_per_second + rate) / 4;
                source.verified = source.verified.saturating_add(bytes);
                source.last = now;
                source.retried = false;
                return;
            }
        } else if self.0.len() == MAX_SOURCES
            && let Some((&oldest, _)) = self.0.iter().min_by_key(|(_, source)| source.last)
        {
            self.0.remove(&oldest);
        }
        self.0.insert(
            addr,
            Source {
                verified: bytes,
                bytes_per_second: rate,
                last: now,
                retried: false,
            },
        );
    }

    pub(super) fn preferred(&self, now: Instant) -> Vec<PeerHandle> {
        let mut sources: Vec<_> = self
            .0
            .iter()
            .filter(|(_, s)| {
                !s.retried && s.verified >= MIN_VERIFIED && now.duration_since(s.last) < MAX_AGE
            })
            .collect();
        sources.sort_unstable_by_key(|&(&addr, s)| {
            let recent = now.duration_since(s.last) <= RECENT;
            (
                Reverse((recent, s.bytes_per_second, s.verified, s.last)),
                addr,
            )
        });
        sources
            .into_iter()
            .take(MAX_PREFERRED)
            .map(|(&addr, _)| addr)
            .collect()
    }

    // A failed reconnect must earn priority again with fresh, verified data.
    pub(super) fn take_retry(&mut self, addr: PeerHandle, now: Instant) -> bool {
        let Some(source) = self.0.get(&addr) else {
            return false;
        };
        if source.retried || now.duration_since(source.last) > RECENT {
            return false;
        }
        if !self.preferred(now).contains(&addr) {
            return false;
        }
        self.0.get_mut(&addr).unwrap().retried = true;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(port: u16) -> PeerHandle {
        ([127, 0, 0, 1], port).into()
    }

    #[test]
    fn a_retry_needs_new_verified_data_to_jump_the_queue_again() {
        let mut sources = Sources::default();
        let now = Instant::now();
        let elapsed = Duration::from_millis(100);
        sources.verified(peer(1), MIN_VERIFIED / 2, elapsed, now);
        assert!(sources.preferred(now).is_empty());
        sources.verified(peer(1), MIN_VERIFIED / 2, elapsed, now);
        assert!(sources.take_retry(peer(1), now));
        assert!(!sources.take_retry(peer(1), now));
        assert!(sources.preferred(now).is_empty());
        sources.verified(peer(1), MIN_VERIFIED, elapsed, now);
        assert_eq!(sources.preferred(now), [peer(1)]);
        assert!(sources.preferred(now + MAX_AGE).is_empty());
        assert!(sources.take_retry(peer(1), now));
    }

    #[test]
    fn recent_samples_outrank_old_bursts_and_both_limits_hold() {
        let mut sources = Sources::default();
        let now = Instant::now();
        let later = now + RECENT + Duration::from_secs(1);
        sources.verified(peer(1), MIN_VERIFIED, Duration::from_millis(20), now);
        sources.verified(peer(2), MIN_VERIFIED, Duration::from_secs(1), later);
        assert_eq!(sources.preferred(later), [peer(2), peer(1)]);
        assert!(!sources.take_retry(peer(1), later));
        for port in 3..=MAX_SOURCES as u16 + 1 {
            sources.verified(peer(port), MIN_VERIFIED, Duration::from_millis(50), later);
        }
        assert_eq!(sources.0.len(), MAX_SOURCES);
        assert!(!sources.0.contains_key(&peer(1)));
        assert_eq!(sources.preferred(later).len(), MAX_PREFERRED);
        assert!(!sources.take_retry(peer(2), later));
    }
}
