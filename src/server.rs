//! Shared lifecycle for the CLI and applications embedding CrabServer.

use std::{
    collections::HashMap,
    net::Ipv4Addr,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, ensure};
use tokio::{
    io::AsyncReadExt,
    sync::watch,
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::{
    config::{Args, MAX_META, Settings},
    discovery,
    http::{App, Servers, embedded_lan::Network},
    library::Library,
    metainfo::Metadata,
    mount::Mount,
};

/// An independent instance on the current Tokio runtime. Dropping the handle
/// requests shutdown. Await stop() before reusing its port and database.
#[must_use = "dropping the server requests shutdown"]
pub struct CrabServer {
    url: String,
    #[cfg(feature = "desktop-updates")]
    updates: Option<Arc<crate::http::updates::Updater>>,
    network: Option<Network>,
    settings: watch::Receiver<Arc<Settings>>,
    shutdown: CancellationToken,
    supervisor: Option<JoinHandle<Result<()>>>,
}

impl CrabServer {
    /// Bind all configured listeners before returning. Signal handling, logs,
    /// and opening a browser remain the caller's responsibility.
    pub async fn start(args: Args) -> Result<Self> {
        ensure!(
            !args.reset_waf && !args.hash_password && args.import_torrserver.is_none(),
            "maintenance commands cannot start a server"
        );
        let app = open_app(args).await?;
        let mount = Mount::attach(app.library.clone(), app.shutdown.clone()).await?;
        let servers = match Servers::start(&app).await {
            Ok(servers) => servers,
            Err(error) => {
                app.shutdown.cancel();
                if let Some(mount) = mount {
                    mount.close().await?;
                }
                return Err(error);
            }
        };
        let (network, listener) = Network::start(&app).unzip();
        Ok(Self {
            url: servers.console.clone(),
            #[cfg(feature = "desktop-updates")]
            updates: app.updates.clone(),
            network,
            settings: app.library.subscribe(),
            shutdown: app.shutdown.clone(),
            supervisor: Some(tokio::spawn(supervise(app, servers, mount, listener))),
        })
    }

    /// Base URL including the actual bound port and a trailing slash.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The standalone CLI calls this only after graceful HTTP shutdown.
    #[cfg(feature = "desktop-updates")]
    pub fn take_update(&self) -> Option<crate::http::updates::Prepared> {
        self.updates.as_ref()?.take_prepared()
    }

    /// Add or withdraw a mobile host's private IPv4 listener on the existing
    /// HTTP port. Only available for loopback-only embedded servers.
    pub async fn set_lan_address(&self, address: Option<Ipv4Addr>) -> Result<()> {
        self.network
            .as_ref()
            .context("mobile network control unavailable")?
            .set_address(address)
            .await
    }

    /// Subscribe to committed preferences without polling the HTTP API.
    pub fn subscribe_settings(&self) -> watch::Receiver<Arc<Settings>> {
        self.settings.clone()
    }

    pub fn is_running(&self) -> bool {
        !self.shutdown.is_cancelled()
            && self
                .supervisor
                .as_ref()
                .is_some_and(|task| !task.is_finished())
    }

    /// Wait for HTTP shutdown or a listener failure. Safe to cancel and
    /// poll again, for instance when racing against application signals.
    pub async fn wait(&mut self) -> Result<()> {
        let Some(task) = self.supervisor.as_mut() else {
            return Ok(());
        };
        let result = task.await;
        self.supervisor = None;
        result.context("CrabServer supervisor stopped unexpectedly")?
    }

    /// Request termination and wait for cleanup of listeners and the engine.
    pub async fn stop(mut self) -> Result<()> {
        self.shutdown.cancel();
        self.wait().await
    }
}

impl Drop for CrabServer {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

async fn open_app(args: Args) -> Result<App> {
    let open = |args| {
        tokio::task::spawn_blocking(move || {
            let library = Library::open(args).context("open CrabServer data directory")?;
            App::new(library)
        })
    };
    // A mobile host can restart immediately after a bounded shutdown while
    // the previous runtime is finishing its last blocking write. Let redb
    // release the lock. Never override it or retry other startup errors.
    if args.embedded.is_some() {
        for delay in [10, 20, 40, 80, 160] {
            match open(args.clone()).await? {
                Err(error)
                    if matches!(
                        error.downcast_ref::<redb::DatabaseError>(),
                        Some(redb::DatabaseError::DatabaseAlreadyOpen)
                    ) =>
                {
                    tokio::time::sleep(Duration::from_millis(delay)).await
                }
                result => return result,
            }
        }
    }
    open(args).await?
}

async fn supervise(
    app: App,
    mut servers: Servers,
    mount: Option<Mount>,
    listener: Option<JoinHandle<()>>,
) -> Result<()> {
    let library = &app.library;
    let discovery = tokio::spawn(discovery::run_bound(
        library.clone(),
        servers.http_port,
        app.shutdown.clone(),
        app.listening_addresses().to_vec(),
    ));
    let mut workers = JoinSet::new();
    workers.spawn(maintenance(app.clone()));
    workers.spawn(app.clone().watch_rutor());
    workers.spawn(app.clone().run_telegram());
    workers.spawn({
        let library = library.clone();
        async move {
            library.engine.watch_trackers(library.subscribe()).await;
        }
    });
    if let Some(dir) = &library.args.torrentsdir
        && !library.args.rdb
    {
        workers.spawn(import_folder(library.clone(), dir.clone()));
    }

    // Propagate listener failures only after shutting down the other
    // listeners. An early return here would leak the watcher and engine.
    let result = tokio::select! {
        _ = app.shutdown.cancelled() => Ok(()),
        result = wait_for_listener(&mut servers) => result,
    };
    info!("Stopping CrabServer");
    app.shutdown.cancel();
    // The host may be entering the background while a player keeps an
    // incomplete response open. Leave time to close the database as well.
    let grace = if library.args.embedded.is_some() {
        Duration::from_millis(650)
    } else {
        Duration::from_secs(4)
    };
    servers.control.graceful_shutdown(Some(grace));
    if let Some(task) = listener {
        let _ = task.await;
    }
    workers.shutdown().await;
    let unmounted = if let Some(mount) = mount {
        mount.close().await
    } else {
        Ok(())
    };
    library.shutdown().await;

    let drain = async {
        while !servers.tasks.is_empty() {
            wait_for_listener(&mut servers).await?;
        }
        Ok::<(), anyhow::Error>(())
    };
    let drained = match tokio::time::timeout(grace + Duration::from_secs(1), drain).await {
        Ok(done) => done,
        Err(_) => {
            servers.tasks.shutdown().await;
            Err(anyhow::anyhow!("timed out draining HTTP listeners"))
        }
    };
    app.flush_login_history().await;
    discovery.await?;
    result.and(drained).and(unmounted)
}

async fn wait_for_listener(servers: &mut Servers) -> Result<()> {
    let task = servers.tasks.join_next().await.context("no listeners")?;
    task??;
    Ok(())
}

async fn maintenance(app: App) {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        tick.tick().await;
        app.maintain().await;
    }
}

async fn import_folder(library: Arc<Library>, path: PathBuf) {
    let mut known = HashMap::new();
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    loop {
        tick.tick().await;
        if let Err(error) = read_directory(&library, &path, &mut known).await {
            warn!(%error, "torrent folder scan failed");
        }
    }
}

async fn read_directory(
    library: &Arc<Library>,
    path: &std::path::Path,
    known: &mut HashMap<PathBuf, SystemTime>,
) -> Result<()> {
    let mut entries = tokio::fs::read_dir(path).await?;
    let mut current = HashMap::with_capacity(known.len());
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("torrent"))
        {
            continue;
        }
        let info = entry.metadata().await?;
        if !info.is_file() || info.len() > MAX_META as u64 {
            continue;
        }
        let modified = info.modified()?;
        current.insert(path.clone(), modified);
        if known.get(&path) == Some(&modified) {
            continue;
        }
        let mut data = Vec::with_capacity(info.len() as usize);
        tokio::fs::File::open(&path)
            .await?
            .take(MAX_META as u64 + 1)
            .read_to_end(&mut data)
            .await?;
        match Metadata::parse(data.into()) {
            Ok(meta) => library.import_file(meta).await?,
            Err(error) => warn!(%error, path = %path.display(), "invalid torrent file"),
        }
    }
    *known = current;
    Ok(())
}
