//! Secure WebTorrent trackers discover peers. Each peer supplies an ordered
//! WebRTC data channel to the same BitTorrent engine that handles TCP and uTP.

mod channel;
mod stun;
mod tracker;

#[cfg(test)]
mod tests;

use std::{collections::HashMap, net::SocketAddr, sync::Arc, time::Duration};

use anyhow::{Context, Result, ensure};
use futures_util::stream::BoxStream;
use librqbit::{TorrentStatsProvider, WebTorrent};
use parking_lot::Mutex;
use tokio::{
    io::DuplexStream,
    sync::{Semaphore, mpsc, oneshot},
    task::JoinSet,
    time::timeout,
};
use url::Url;

use crate::config::{Args, Settings};

pub(super) const MAX_TRACKERS: usize = 3;
const MAX_CHANNELS: usize = 8;
const PIPE_SIZE: usize = 128 * 1024;
type Id = [u8; 20];
type PeerKey = (Id, SocketAddr);
type Waiting = Mutex<HashMap<PeerKey, oneshot::Sender<DuplexStream>>>;

pub(super) fn enabled(args: &Args, settings: &Settings) -> bool {
    settings.enable_webtorrent
        && !args.offline
        && args.proxyurl.is_none()
        && !settings.force_encrypt
}

pub(super) fn adapter(args: &Args, settings: &Settings) -> Option<Arc<dyn WebTorrent>> {
    enabled(args, settings).then(|| {
        let options = Options {
            allow_local: args.allow_local_sources,
            ipv6: settings.enable_ipv6,
            stun: settings.webtorrent_stun.clone(),
            #[cfg(test)]
            tls: None,
        };
        let limit = match settings.connections_limit {
            0 => MAX_CHANNELS,
            n => MAX_CHANNELS.min(n),
        };
        Arc::new(Transport::new(options, limit)) as Arc<dyn WebTorrent>
    })
}

#[derive(Debug)]
struct Options {
    allow_local: bool,
    ipv6: bool,
    stun: String,
    #[cfg(test)]
    tls: Option<Arc<tokio_rustls::rustls::ClientConfig>>,
}

#[derive(Debug, Clone)]
struct Transport {
    options: Arc<Options>,
    channels: Arc<Semaphore>,
    waiting: Arc<Waiting>,
}

impl Transport {
    fn new(options: Options, limit: usize) -> Self {
        Self {
            options: Arc::new(options),
            channels: Arc::new(Semaphore::new(limit)),
            waiting: Arc::default(),
        }
    }
}

impl WebTorrent for Transport {
    fn peers(
        &self,
        info_hash: Id,
        peer_id: Id,
        trackers: Vec<Url>,
        stats: Arc<dyn TorrentStatsProvider>,
    ) -> BoxStream<'static, SocketAddr> {
        let transport = self.clone();
        Box::pin(async_stream::stream! {
            let (tx, mut rx) = mpsc::channel(MAX_CHANNELS);
            let mut tasks = JoinSet::new();
            for url in trackers.into_iter().take(MAX_TRACKERS) {
                let swarm = Swarm {
                    transport: transport.clone(),
                    info_hash,
                    peer_id,
                    ready: tx.clone(),
                    stats: stats.clone(),
                };
                tasks.spawn(tracker::run(swarm, url));
            }
            drop(tx);
            while let Some(addr) = rx.recv().await {
                yield addr;
            }
        })
    }

    fn take(&self, info_hash: Id, addr: SocketAddr) -> Option<DuplexStream> {
        let sender = self.waiting.lock().remove(&(info_hash, addr))?;
        let (client, peer) = tokio::io::duplex(PIPE_SIZE);
        sender.send(peer).ok()?;
        Some(client)
    }
}

#[derive(Clone)]
struct Swarm {
    transport: Transport,
    info_hash: Id,
    peer_id: Id,
    ready: mpsc::Sender<SocketAddr>,
    stats: Arc<dyn TorrentStatsProvider>,
}

impl Swarm {
    // Let the engine apply its per-torrent peer limit before allocating buffers.
    // No loopback listener or extra port is required for this hand-off.
    async fn publish(&self, addr: SocketAddr) -> Result<DuplexStream> {
        let key = (self.info_hash, addr);
        let (sender, receiver) = oneshot::channel();
        {
            let mut waiting = self.transport.waiting.lock();
            ensure!(!waiting.contains_key(&key), "duplicate WebRTC peer");
            waiting.insert(key, sender);
        }
        let result = timeout(Duration::from_secs(8), async {
            self.ready.send(addr).await.context("torrent closed")?;
            receiver.await.context("connection cancelled")
        })
        .await;
        // A successful take removes its sender. Avoid deleting a replacement
        // in case this endpoint has already established another channel.
        if !matches!(result, Ok(Ok(_))) {
            let mut waiting = self.transport.waiting.lock();
            if waiting.get(&key).is_some_and(oneshot::Sender::is_closed) {
                waiting.remove(&key);
            }
        }
        result?
    }
}
