mod cache;
mod peers;
mod reader;
mod trackers;
mod webtorrent;

use std::{
    net::{Ipv6Addr, SocketAddr},
    num::{NonZeroU32, NonZeroUsize},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ConnectionOptions, DhtSessionConfig,
    ListenerMode, ListenerOptions, PeerConnectionOptions, Session, SessionOptions,
    limits::LimitsConfig, storage::StorageFactoryExt,
};
use tokio::sync::{Mutex, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::{
    config::{Args, MIB, Settings},
    metainfo::{Metadata, Record, magnet},
};

pub(crate) use cache::PieceMap;
pub use cache::PieceState;
pub use reader::{Live, Reader, ReaderState};

pub(crate) const CACHE_EXHAUSTED: &str = "memory cache budget exhausted";
pub(crate) const READER_LIMIT: &str = "server reader limit reached";
pub(crate) const TORRENT_READER_LIMIT: &str = "all torrent readers are in use";

/// One shared peer listener and DHT, created lazily on the first network operation.
pub struct Engine {
    args: Arc<Args>,
    session: Mutex<Option<Arc<Session>>>,
    memory: Arc<Semaphore>,
    resolvers: Semaphore,
    readers: Arc<reader::ReaderLimits>,
    lists: trackers::TrackerLists,
    peer_history: Arc<peers::PeerHistory>,
}

const QUANTUM: u64 = 16 * 1024;

// Bootstrap requests run concurrently. A provider may filter a host or
// drop traffic on one of the ports, especially on a cold mobile start.
const DHT_BOOTSTRAP: &[&str] = &[
    "dht.transmissionbt.com:6881",
    "dht.libtorrent.org:25401",
    "router.utorrent.com:6881",
    "router.bittorrent.com:6881",
    "dht.aelitis.com:6881",
    "dht.anacrolix.link:42069",
];

fn dht_config(args: &Args, settings: &Settings) -> Option<DhtSessionConfig> {
    if args.offline || settings.disable_dht {
        return None;
    }
    let bootstrap = if args.dht_bootstrap.is_empty() {
        DHT_BOOTSTRAP.iter().map(|host| host.to_string()).collect()
    } else {
        args.dht_bootstrap.clone()
    };
    Some(DhtSessionConfig {
        persistence: None,
        bootstrap_addrs: Some(bootstrap),
        ..Default::default()
    })
}

impl Engine {
    pub fn new(args: Arc<Args>) -> Self {
        Self {
            memory: Arc::new(Semaphore::new(
                (u64::from(args.memory_mib) * MIB / QUANTUM) as usize,
            )),
            lists: trackers::TrackerLists::new(&args),
            peer_history: Arc::default(),
            readers: reader::ReaderLimits::new(args.max_readers),
            args,
            session: Mutex::new(None),
            resolvers: Semaphore::new(if crate::ROUTER_LITE { 1 } else { 4 }),
        }
    }

    pub fn reserved_bytes(&self) -> u64 {
        u64::from(self.args.memory_mib) * MIB - self.memory.available_permits() as u64 * QUANTUM
    }

    pub fn active_readers(&self) -> usize {
        self.readers.active()
    }

    async fn session(&self, settings: &Settings) -> Result<Arc<Session>> {
        let mut current = self.session.lock().await;
        if let Some(session) = current.as_ref() {
            return Ok(session.clone());
        }
        let mode = if settings.disable_tcp {
            ListenerMode::UtpOnly
        } else if settings.disable_utp || self.args.offline || self.args.proxyurl.is_some() {
            ListenerMode::TcpOnly
        } else {
            ListenerMode::TcpAndUtp
        };
        let addr = self.args.torrentaddr.unwrap_or_else(|| {
            SocketAddr::from((Ipv6Addr::UNSPECIFIED, settings.peers_listen_port))
        });
        let listen =
            (!self.args.offline || self.args.torrentaddr.is_some()).then_some(ListenerOptions {
                listen_addr: addr,
                ipv4_only: !settings.enable_ipv6,
                mode,
                enable_upnp_port_forwarding: !settings.disable_upnp && !self.args.offline,
                max_pending_incoming_handshake_checks: if crate::ROUTER_LITE { 4 } else { 32 },
                ..Default::default()
            });
        let options = SessionOptions {
            dht: dht_config(&self.args, settings),
            disable_trackers: self.args.offline,
            webtorrent: if crate::ROUTER_LITE {
                None
            } else {
                webtorrent::adapter(&self.args, settings)
            },
            disable_local_service_discovery: self.args.offline || !settings.enable_lpd,
            local_discovery_ipv4_only: !settings.lpd_ipv6,
            prefer_encryption: !self.args.offline,
            force_encryption: settings.force_encrypt,
            ipv4_only: !settings.enable_ipv6,
            disable_upload: settings.disable_upload,
            peer_limit: Some(settings.connections_limit),
            runtime_worker_threads: Some(self.readers.io_slots()),
            listen,
            connect: Some(ConnectionOptions {
                proxy_url: self.args.proxyurl.clone(),
                enable_tcp: !settings.disable_tcp,
                peer_opts: Some(PeerConnectionOptions {
                    // The engine starts at 48 blocks and grows the queue
                    // only for peers that deliver them fast enough.
                    max_request_window: Some(if crate::ROUTER_LITE { 32 } else { 256 }),
                    connect_timeout: Some(Duration::from_secs(8)),
                    read_write_timeout: Some(Duration::from_secs(30)),
                    // A player can stop reading for tens of seconds once its
                    // buffer fills. Some seeds close a silent socket after 10s.
                    keep_alive_interval: Some(Duration::from_secs(5)),
                }),
            }),
            ratelimits: LimitsConfig {
                download_bps: NonZeroU32::new(settings.download_rate_limit * 1024),
                upload_bps: NonZeroU32::new(settings.upload_rate_limit * 1024),
            },
            client_name_and_version: Some(crate::VERSION.into()),
            ..Default::default()
        };
        let session = Session::new_with_opts(self.args.path.clone(), options).await?;
        *current = Some(session.clone());
        Ok(session)
    }

    pub async fn stop(&self) {
        let mut session = self.session.lock().await;
        self.forget_peers(None);
        if let Some(old) = session.take() {
            old.stop().await;
        }
    }

    pub async fn resolve(&self, record: &Record, settings: &Settings) -> Result<Metadata> {
        let _slot = self.resolvers.acquire().await?;
        let session = self.session(settings).await?;
        let trackers = self.trackers(&record.trackers, record.private, settings);
        let link = magnet(&record.hash, "", &trackers);
        let options = AddTorrentOptions {
            list_only: true,
            private_magnet: record.private,
            disable_pex: self.args.offline || settings.disable_pex,
            metadata_pex_filter: Some(if self.args.allow_local_sources {
                |_| true
            } else {
                crate::links::is_public
            }),
            initial_peers: Some(self.initial_peers(record, None, settings)),
            pending_trackers: self.pending_trackers(&trackers, record.private, settings),
            ..Default::default()
        };
        let response = session
            .add_torrent(AddTorrent::from_url(link), Some(options))
            .await?;
        let AddTorrentResponse::ListOnly(result) = response else {
            bail!("expected metainfo without starting a download");
        };
        let mut meta = Metadata::parse(result.torrent_bytes)?;
        ensure!(meta.hash == record.hash, "magnet metadata hash mismatch");
        if !record.private && !meta.private {
            meta.peers = result.seen_peers.into_iter().take(128).collect();
        }
        meta.trackers.clone_from(&record.trackers);
        Ok(meta)
    }

    pub async fn start(
        &self,
        meta: &Metadata,
        record: &Record,
        settings: &Settings,
        cancel: CancellationToken,
    ) -> Result<Arc<Live>> {
        let capacity = settings.capacity(&self.args).min(meta.total);
        let piece_length = meta.piece_length;
        let total = meta.total;
        let cache = if settings.use_disk {
            let path = if settings.torrents_save_path.as_os_str().is_empty() {
                self.args.path.join("cache")
            } else {
                settings.torrents_save_path.clone()
            };
            tokio::fs::create_dir_all(&path).await?;
            if settings.remove_cache_on_drop {
                let file = tempfile::tempfile_in(path)?;
                cache::Cache::new(capacity, piece_length, total, Some(file), None)?
            } else {
                let torrent = meta.bytes.clone();
                let stop = cancel.clone();
                tokio::task::spawn_blocking(move || {
                    cache::Cache::persistent(&path, capacity, piece_length, total, &torrent, &stop)
                })
                .await??
            }
        } else {
            let amount = u32::try_from(capacity.div_ceil(QUANTUM))?;
            let budget = self
                .memory
                .clone()
                .try_acquire_many_owned(amount)
                .context(CACHE_EXHAUSTED)?;
            cache::Cache::new(capacity, piece_length, total, None, Some(budget))?
        };
        let trackers = self.trackers(&record.trackers, meta.private, settings);
        let options = AddTorrentOptions {
            initial_peers: Some(self.initial_peers(record, Some(meta), settings)),
            disable_pex: self.args.offline || settings.disable_pex,
            progressive_max_inflight_pieces: NonZeroUsize::new(
                usize::try_from(capacity.div_ceil(meta.piece_length))?.clamp(1, 16),
            ),
            storage_factory: Some(cache::Factory(cache.clone()).boxed()),
            ..Default::default()
        };
        ensure!(!cancel.is_cancelled(), "torrent closed");
        let session = self.session(settings).await?;
        let add = AddTorrent::from_bytes(meta.for_engine(&trackers));
        let result = session.add_torrent(add, Some(options)).await?;
        let AddTorrentResponse::Added(_, handle) = result else {
            bail!("previous torrent session is still closing");
        };
        Ok(Live::new(
            session,
            handle,
            cache,
            self.readers.clone(),
            self.peer_history.clone(),
            settings,
            cancel,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_dht_bootstrap_never_adds_public_nodes() -> Result<()> {
        let mut args = Args::local(0, ".")?;
        let mut settings = Settings::default();
        let default = dht_config(&args, &settings).unwrap();
        assert_eq!(default.bootstrap_addrs.unwrap(), DHT_BOOTSTRAP);
        args.dht_bootstrap = vec!["127.0.0.1:1024".into()];
        let custom = dht_config(&args, &settings).unwrap();
        assert_eq!(custom.bootstrap_addrs.unwrap(), args.dht_bootstrap);
        settings.disable_dht = true;
        assert!(dht_config(&args, &settings).is_none());
        args.offline = true;
        assert!(dht_config(&args, &Settings::default()).is_none());
        Ok(())
    }
}
