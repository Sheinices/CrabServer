//! Short-lived, per-torrent hints. Never write learned addresses to a Record.
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    time::{Duration, Instant},
};

use parking_lot::Mutex;

use super::Engine;
use crate::{
    config::Settings,
    links::is_public,
    metainfo::{Metadata, Record},
};

const MAX_TORRENTS: usize = 128;
const MAX_PEERS: usize = 8;
const LIFETIME: Duration = Duration::from_secs(15 * 60);

struct Recent {
    closed: Instant,
    peers: Vec<SocketAddr>,
}

#[derive(Default)]
pub(super) struct PeerHistory(Mutex<HashMap<String, Recent>>);

impl PeerHistory {
    pub(super) fn remember(&self, hash: String, mut peers: Vec<SocketAddr>, now: Instant) {
        let mut history = self.0.lock();
        history.remove(&hash);
        if peers.is_empty() {
            return;
        }
        if history.len() == MAX_TORRENTS
            && let Some((oldest, _)) = history.iter().min_by_key(|(_, entry)| entry.closed)
        {
            let oldest = oldest.clone();
            history.remove(&oldest);
        }
        peers.truncate(MAX_PEERS);
        history.insert(hash, Recent { closed: now, peers });
    }

    fn recent(&self, hash: &str, now: Instant) -> Vec<SocketAddr> {
        let mut history = self.0.lock();
        let Some(entry) = history.get(hash) else {
            return Vec::new();
        };
        if now.duration_since(entry.closed) >= LIFETIME {
            history.remove(hash);
            return Vec::new();
        }
        entry.peers.clone()
    }

    pub(super) fn forget(&self, hash: Option<&str>) {
        if let Some(hash) = hash {
            self.0.lock().remove(hash);
        } else {
            self.0.lock().clear();
        }
    }
}

impl Engine {
    pub(crate) fn expire_peers(&self) {
        let now = Instant::now();
        self.peer_history
            .0
            .lock()
            .retain(|_, entry| now.duration_since(entry.closed) < LIFETIME);
    }

    pub(crate) fn forget_peers(&self, hash: Option<&str>) {
        self.peer_history.forget(hash);
    }

    pub(super) fn initial_peers(
        &self,
        record: &Record,
        meta: Option<&Metadata>,
        settings: &Settings,
    ) -> Vec<SocketAddr> {
        let explicit = self
            .args
            .peer
            .iter()
            .chain(&record.peers)
            .copied()
            .take(128);
        // The resolver puts the verified metadata source first. A successful
        // handshake helps the cold start but earns no lasting speed credit.
        let discovered = meta.map_or(&[][..], |m| m.peers.as_slice());
        let (source, rest) = discovered.split_at(discovered.len().min(1));
        let candidates = source
            .iter()
            .copied()
            .chain(explicit)
            .chain(rest.iter().copied());
        let mut seen = HashSet::new();
        let mut peers: Vec<_> = candidates.filter(|p| seen.insert(*p)).collect();
        if record.private || meta.is_some_and(|m| m.private) {
            return peers;
        }

        // Even if all remembered addresses have gone stale, leave room for
        // fresh discovery. Offline mode can only reorder the supplied peers.
        let limit = (settings.connections_limit / 2).max(usize::from(peers.is_empty()));
        let mut preferred: Vec<_> = self
            .peer_history
            .recent(&record.hash, Instant::now())
            .into_iter()
            .filter(|addr| {
                addr.port() != 0
                    && (settings.enable_ipv6 || addr.is_ipv4())
                    && (seen.contains(addr)
                        || (!self.args.offline
                            && (self.args.allow_local_sources || is_public(addr.ip()))))
            })
            .take(limit)
            .collect();
        if preferred.is_empty() {
            return peers;
        }
        peers.retain(|addr| !preferred.contains(addr));
        preferred.extend(peers);
        preferred
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use clap::Parser;

    use super::*;
    use crate::config::Args;

    fn engine(offline: bool) -> Engine {
        let mut args = Args::parse_from(["test"]);
        args.offline = offline;
        Engine::new(Arc::new(args))
    }

    #[test]
    fn history_expires_and_bounds_both_torrents_and_addresses() {
        let history = PeerHistory::default();
        let now = Instant::now();
        let many: Vec<SocketAddr> = (1..=16).map(|p| ([1, 2, 3, 4], p).into()).collect();
        history.remember("old".into(), many.clone(), now);
        assert_eq!(history.recent("old", now), many[..MAX_PEERS]);
        let later = now + Duration::from_secs(1);
        for n in 0..MAX_TORRENTS {
            history.remember(n.to_string(), many.clone(), later);
        }
        assert!(history.recent("old", later).is_empty());
        assert_eq!(history.0.lock().len(), MAX_TORRENTS);
        assert!(history.recent("0", later + LIFETIME).is_empty());
        history.forget(Some("1"));
        assert!(history.recent("1", later).is_empty());
        history.forget(None);
        assert!(history.0.lock().is_empty());
    }

    #[test]
    fn history_respects_torrent_network_and_discovery_limits() {
        let engine = engine(false);
        let mut settings = Settings {
            connections_limit: 4,
            enable_ipv6: false,
            ..Default::default()
        };
        let mut record = Record::new("one".into());
        let first = ([1, 2, 3, 4], 1000).into();
        let second = ([1, 2, 3, 5], 2000).into();
        let fresh = ([1, 2, 3, 6], 3000).into();
        record.peers = vec![fresh, first, fresh];
        engine.peer_history.remember(
            record.hash.clone(),
            vec![
                ([127, 0, 0, 1], 1234).into(),
                "[2606:4700:4700::1111]:4321".parse().unwrap(),
                first,
                second,
                ([1, 2, 3, 7], 4000).into(),
            ],
            Instant::now(),
        );
        assert_eq!(
            engine.initial_peers(&record, None, &settings),
            [first, second, fresh]
        );
        assert!(
            engine
                .initial_peers(&Record::new("two".into()), None, &settings)
                .is_empty()
        );
        record.private = true;
        assert_eq!(
            engine.initial_peers(&record, None, &settings),
            [fresh, first]
        );
        record.private = false;
        settings.connections_limit = 1;
        assert_eq!(
            engine.initial_peers(&record, None, &settings),
            [fresh, first]
        );
    }

    #[test]
    fn offline_only_reorders_supplied_peers() {
        let engine = engine(true);
        let mut record = Record::new("one".into());
        let first = ([127, 0, 0, 1], 1000).into();
        let fast = ([127, 0, 0, 1], 2000).into();
        record.peers = vec![first, fast];
        engine.peer_history.remember(
            record.hash.clone(),
            vec![([1, 2, 3, 4], 3000).into(), fast],
            Instant::now(),
        );
        assert_eq!(
            engine.initial_peers(&record, None, &Settings::default()),
            [fast, first]
        );
    }
}
