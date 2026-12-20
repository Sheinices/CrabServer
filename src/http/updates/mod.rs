//! The browser requests a version, never a URL, file name, executable or command.
mod archive;
mod install;
mod release;
#[cfg(unix)]
mod service;

pub use install::{Prepared, confirm_restart};

use std::{
    net::SocketAddr,
    panic::AssertUnwindSafe,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    Extension, Json,
    body::Bytes,
    extract::{ConnectInfo, State},
    http::{HeaderMap, StatusCode, header},
};
use futures_util::FutureExt;
use parking_lot::Mutex;
use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{
    ApiError, App, Result, decode,
    security::{self, Access},
};
use crate::config::Args;
use release::Release;

const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 3600);
const RETRY_INTERVAL: Duration = Duration::from_secs(15 * 60);
const MANUAL_INTERVAL: Duration = Duration::from_secs(60);
const PLAYBACK_GRACE: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    #[default]
    Idle,
    Checking,
    Downloading,
    Verifying,
    Waiting,
    Restarting,
}

#[derive(Default)]
struct Status {
    phase: Phase,
    checked: Option<Instant>,
    checked_at: Option<u64>,
    release: Option<Release>,
    error: Option<&'static str>,
    bytes: u64,
    cancel: CancellationToken,
    prepared: Option<Prepared>,
    readers: usize,
    last_media: Option<Instant>,
}

impl Status {
    fn busy(&self) -> bool {
        self.readers > 0
            || self
                .last_media
                .is_some_and(|last| last.elapsed() < PLAYBACK_GRACE)
    }

    fn check_due(&self, manual: bool) -> bool {
        let interval = if manual {
            MANUAL_INTERVAL
        } else if self.error == Some("check") {
            RETRY_INTERVAL
        } else {
            CHECK_INTERVAL
        };
        self.phase == Phase::Idle && self.checked.is_none_or(|last| last.elapsed() >= interval)
    }
}

#[derive(Clone)]
enum Target {
    Standalone(install::Target),
    #[cfg(unix)]
    Service(service::Service),
}

impl Target {
    fn current(args: &Args, desktop: bool) -> Option<Self> {
        if args.rdb || args.port == 0 {
            return None;
        }
        if !desktop {
            #[cfg(unix)]
            if let Some(service) = service::Service::current() {
                return Some(Self::Service(service));
            }
            // A supervisor owns the process lifetime even if the program
            // directory happens to be writable by the service account.
            if !cfg!(target_os = "linux")
                || std::env::var_os("INVOCATION_ID").is_some()
                || std::process::id() == 1
            {
                return None;
            }
        } else if args.trusted_proxy.is_some() || args.public_url.is_some() {
            return None;
        }
        let target = install::Target::current(args.gst, args.gst_worker.is_some())?;
        Some(Self::Standalone(target))
    }

    fn available(&self) -> bool {
        match self {
            Self::Standalone(_) => true,
            #[cfg(unix)]
            Self::Service(service) => service.available(),
        }
    }

    fn recovered(&self) -> bool {
        match self {
            Self::Standalone(_) => install::recovered(),
            #[cfg(unix)]
            Self::Service(service) => service.recovered(),
        }
    }
}

pub(crate) struct Updater {
    current: Version,
    target: Option<Target>,
    worker: bool,
    status: Mutex<Status>,
}

pub(super) struct Playback(Arc<Updater>);

impl Drop for Playback {
    fn drop(&mut self) {
        let mut state = self.0.status.lock();
        state.readers -= 1;
        state.last_media = Some(Instant::now());
    }
}

impl Updater {
    pub(super) fn new(args: &Args) -> Option<Arc<Self>> {
        let desktop = args.standalone?;
        if args.offline || args.embedded.is_some() || args.disable_updates {
            return None;
        }
        release::package()?;
        let target = Target::current(args, desktop);
        let worker = match &target {
            Some(Target::Standalone(target)) => target.worker,
            _ => args.gst && args.gst_worker.is_none(),
        };
        let mut status = Status::default();
        if target.as_ref().is_some_and(Target::recovered) {
            status.error = Some("restored");
            status.checked = Some(Instant::now());
        }
        Some(Arc::new(Self {
            current: Version::parse(env!("CARGO_PKG_VERSION")).ok()?,
            target,
            worker,
            status: Mutex::new(status),
        }))
    }

    // Admission and the final idle check use the same lock. A request either
    // postpones the restart through the end of its body or gets a retry.
    pub(super) fn playback(self: &Arc<Self>) -> Result<Option<Playback>> {
        if self.target.is_none() {
            return Ok(None);
        }
        let mut state = self.status.lock();
        if state.phase == Phase::Restarting {
            return Err(ApiError::busy("server restarting"));
        }
        state.readers += 1;
        Ok(Some(Playback(self.clone())))
    }

    pub(crate) fn take_prepared(&self) -> Option<Prepared> {
        self.status.lock().prepared.take()
    }

    fn view(&self, allowed: bool) -> Json<Value> {
        let blocked = match &self.target {
            None => Some("manual"),
            Some(target) if !target.available() => Some("setup"),
            Some(_) if !allowed => Some("local"),
            Some(_) => None,
        };
        let status = self.status.lock();
        let release = status.release.as_ref();
        Json(json!({
            "current": self.current.to_string(),
            "latest": release.map(|r| r.version.to_string()),
            "tag": release.map(|r| &r.tag),
            "available": release.is_some_and(|r| r.version > self.current),
            "installable": blocked.is_none(),
            "blocked": blocked,
            "archive": release.map(|r| &r.name),
            "size": release.map(|r| r.size),
            "phase": status.phase,
            "received": status.bytes,
            "checked_at": status.checked_at,
            "error": status.error,
        }))
    }

    fn check(self: &Arc<Self>, manual: bool) {
        let mut state = self.status.lock();
        if !state.check_due(manual) {
            return;
        }
        state.phase = Phase::Checking;
        state.error = None;
        let updates = self.clone();
        let worker = self.worker;
        tokio::spawn(async move {
            let result = AssertUnwindSafe(release::latest(worker))
                .catch_unwind()
                .await;
            let mut status = updates.status.lock();
            status.checked = Some(Instant::now());
            match result {
                Ok(Ok(release)) => {
                    status.release = Some(release);
                    status.checked_at = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .ok()
                        .map(|duration| duration.as_secs());
                }
                _ => status.error = Some("check"),
            }
            status.phase = Phase::Idle;
        });
    }

    fn install(self: &Arc<Self>, app: App, version: &str) -> Result<()> {
        let target = self
            .target
            .clone()
            .filter(Target::available)
            .ok_or_else(forbidden)?;
        let mut state = self.status.lock();
        let release = state
            .release
            .as_ref()
            .filter(|release| {
                release.version > self.current && release.version.to_string() == version
            })
            .filter(|_| state.phase == Phase::Idle && state.error != Some("check"))
            .cloned()
            .ok_or_else(|| conflict("no matching update"))?;
        state.phase = Phase::Downloading;
        state.bytes = 0;
        state.error = None;
        state.cancel = CancellationToken::new();
        let cancel = state.cancel.clone();
        let updates = self.clone();
        tokio::spawn(async move {
            let task = updates.prepare(&app, target, release, &cancel);
            tokio::select! {
                _ = cancel.cancelled() => {}
                _ = app.shutdown.cancelled() => {}
                result = AssertUnwindSafe(task).catch_unwind() => {
                    if !matches!(result, Ok(Ok(()))) {
                        if let Ok(Err(error)) = result {
                            tracing::warn!(%error, "server update failed");
                        }
                        let mut status = updates.status.lock();
                        if !cancel.is_cancelled() {
                            status.error = Some(match status.phase {
                                Phase::Downloading => "download",
                                Phase::Waiting | Phase::Restarting => "install",
                                _ => "verify",
                            });
                            status.phase = Phase::Idle;
                        }
                    }
                }
            }
        });
        Ok(())
    }

    async fn prepare(
        &self,
        app: &App,
        target: Target,
        release: Release,
        cancel: &CancellationToken,
    ) -> anyhow::Result<()> {
        let size = release.size;
        let progress = |received| {
            let mut status = self.status.lock();
            if !cancel.is_cancelled() {
                status.bytes = received;
                if received == size {
                    status.phase = Phase::Verifying;
                }
            }
        };
        match target {
            Target::Standalone(target) => {
                let prepared = target.prepare(release, progress).await?;
                if self.begin_restart(app, cancel, Some(prepared)).await? {
                    app.shutdown.cancel();
                }
            }
            #[cfg(unix)]
            Target::Service(service) => {
                use tokio::io::AsyncReadExt;

                let mut socket = service.prepare(&release, progress).await?;
                tokio::select! {
                    _ = socket.read_u8() => anyhow::bail!("update helper disconnected"),
                    ready = self.begin_restart(app, cancel, None) => {
                        if ready? {
                            service::commit(socket).await?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    async fn begin_restart(
        &self,
        app: &App,
        cancel: &CancellationToken,
        mut prepared: Option<Prepared>,
    ) -> anyhow::Result<bool> {
        // Only a standalone launch replaces its own files. For a service the
        // verified package stays in a private host directory until commit.
        let mut verified = false;
        loop {
            let in_use = app.library.playback_active();
            let idle = {
                let mut status = self.status.lock();
                if cancel.is_cancelled() || app.shutdown.is_cancelled() {
                    return Ok(false);
                }
                let idle = !in_use && !status.busy();
                if idle && (prepared.is_none() || verified) {
                    status.phase = Phase::Restarting;
                    status.prepared = prepared;
                    break;
                }
                status.phase = if idle {
                    Phase::Verifying
                } else {
                    Phase::Waiting
                };
                idle
            };
            if idle && let Some(files) = prepared.take() {
                // A user can change files during a long viewing session.
                // Verify again before stopping the working server, then
                // check the playback lock once more after disk I/O.
                prepared = tokio::task::spawn_blocking(move || {
                    files.validate()?;
                    Ok::<_, anyhow::Error>(Some(files))
                })
                .await??;
                verified = true;
            } else {
                verified = false;
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
        // Keep status visible for one poll before the old listeners drain.
        tokio::time::sleep(Duration::from_secs(2)).await;
        Ok(!app.shutdown.is_cancelled())
    }

    fn cancel(&self) -> Result<()> {
        let mut status = self.status.lock();
        if !matches!(
            status.phase,
            Phase::Downloading | Phase::Verifying | Phase::Waiting
        ) {
            return Err(conflict("no pending update"));
        }
        status.cancel.cancel();
        status.phase = Phase::Idle;
        status.bytes = 0;
        Ok(())
    }
}

fn conflict(message: &str) -> ApiError {
    ApiError(StatusCode::CONFLICT, message.into())
}

fn forbidden() -> ApiError {
    ApiError(
        StatusCode::FORBIDDEN,
        "server update unavailable from this panel".into(),
    )
}

fn allowed(app: &App, access: Access, peer: SocketAddr, headers: &HeaderMap) -> bool {
    let args = &app.library.args;
    let headless = args.standalone == Some(false);
    if headless && args.httpauth && access.role == Some(security::Role::Admin) {
        return true;
    }
    if args.public_url.is_some() || args.trusted_proxy.is_some() {
        return false;
    }
    let Some(host) = security::authority(headers) else {
        return false;
    };
    let port = if app.secure {
        args.sslport
    } else {
        app.http_port()
    };
    peer.ip().to_canonical().is_loopback()
        && matches!(host.host(), "127.0.0.1" | "[::1]" | "localhost")
        // An SSH tunnel to a headless server may translate the local port.
        && (headless || host.port_u16().unwrap_or(if app.secure { 443 } else { 80 }) == port)
        && !headers.contains_key("forwarded")
        && !headers.contains_key("x-forwarded-for")
        && !headers.contains_key("x-forwarded-host")
        && !headers.contains_key("x-forwarded-proto")
        && !headers.contains_key("x-real-ip")
}

fn same_panel(app: &App, headers: &HeaderMap) -> bool {
    headers
        .get(header::ORIGIN)
        .is_some_and(|origin| security::is_panel_origin(app, headers, origin.as_bytes()))
        && headers
            .get("sec-fetch-site")
            .is_none_or(|v| v == "same-origin")
}

fn manager(app: &App, access: Access) -> Result<&Arc<Updater>> {
    access.require_admin()?;
    app.updates
        .as_ref()
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "updates disabled".into()))
}

pub(super) async fn status(
    State(app): State<App>,
    Extension(access): Extension<Access>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Value>> {
    let updates = manager(&app, access)?;
    Ok(updates.view(allowed(&app, access, peer, &headers)))
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Check {
        #[serde(default)]
        manual: bool,
    },
    Install {
        version: String,
    },
    Cancel,
}

pub(super) async fn command(
    State(app): State<App>,
    Extension(access): Extension<Access>,
    Extension(operation): Extension<super::waf::Action>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>> {
    let updates = manager(&app, access)?;
    let allowed = allowed(&app, access, peer, &headers);
    let action: Action = decode(&body)?;
    operation.record(match &action {
        Action::Check { .. } => "check",
        Action::Install { .. } => "install",
        Action::Cancel => "cancel",
    });
    if !matches!(action, Action::Check { .. }) && (!allowed || !same_panel(&app, &headers)) {
        return Err(forbidden());
    }
    match action {
        Action::Check { manual } => updates.check(manual),
        Action::Install { version } => updates.install(app.clone(), &version)?,
        Action::Cancel => updates.cancel()?,
    }
    Ok(updates.view(allowed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::Library;
    use clap::Parser;

    #[test]
    fn no_checks_for_embedded_offline_or_disabled_servers() {
        let mut args = Args::parse_from(["crabserver"]);
        assert!(Updater::new(&args).is_none());
        args.standalone = Some(true);
        args.offline = true;
        assert!(Updater::new(&args).is_none());
        args.offline = false;
        args.disable_updates = true;
        assert!(Updater::new(&args).is_none());
    }

    #[tokio::test]
    async fn only_authenticated_admins_can_update_through_a_server_proxy() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("accs.db"), r#"{"admin":"test-account"}"#)?;
        let mut args = Args::local(8090, dir.path())?;
        args.offline = true;
        args.httpauth = true;
        args.standalone = Some(false);
        args.public_url = Some("https://media.example.org".parse()?);
        args.trusted_proxy = Some("127.0.0.1".parse()?);
        let app = App::new(Library::open(args)?)?;
        let peer = "127.0.0.1:12345".parse()?;
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "127.0.0.1:8090".parse()?);
        headers.insert("x-real-ip", "192.0.2.1".parse()?);
        let mut access = Access {
            admin: true,
            guest: false,
            role: Some(security::Role::Admin),
            player_only: false,
        };
        assert!(allowed(&app, access, peer, &headers));
        assert!(!same_panel(&app, &headers));
        headers.insert(header::ORIGIN, "https://player.example.org".parse()?);
        assert!(!same_panel(&app, &headers));
        headers.insert(header::ORIGIN, "https://media.example.org".parse()?);
        assert!(same_panel(&app, &headers));
        headers.insert("sec-fetch-site", "same-site".parse()?);
        assert!(!same_panel(&app, &headers));
        for role in [
            Some(security::Role::User),
            Some(security::Role::Viewer),
            None,
        ] {
            access.role = role;
            assert!(!allowed(&app, access, peer, &headers));
        }
        app.library.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn unauthenticated_updates_stay_on_loopback() -> anyhow::Result<()> {
        let access = Access {
            admin: true,
            guest: false,
            role: None,
            player_only: false,
        };
        for desktop in [true, false] {
            let dir = tempfile::tempdir()?;
            let mut args = Args::local(8090, dir.path())?;
            args.offline = true;
            args.standalone = Some(desktop);
            let app = App::new(Library::open(args)?)?;
            let local = "127.0.0.1:23456".parse()?;
            let remote = "192.168.1.23:23456".parse()?;
            let mut headers = HeaderMap::new();
            headers.insert(header::HOST, "127.0.0.1:8090".parse()?);
            assert!(allowed(&app, access, local, &headers));
            assert!(!allowed(&app, access, remote, &headers));
            headers.insert(header::HOST, "127.0.0.1:18090".parse()?);
            assert_eq!(allowed(&app, access, local, &headers), !desktop);
            headers.insert("x-forwarded-for", "192.168.1.23".parse()?);
            assert!(!allowed(&app, access, local, &headers));
            headers.remove("x-forwarded-for");
            headers.insert(header::HOST, "192.168.1.23:8090".parse()?);
            assert!(!allowed(&app, access, local, &headers));
            app.library.shutdown().await;
        }
        Ok(())
    }

    #[test]
    fn checks_are_coalesced_even_across_open_panels() {
        let mut status = Status::default();
        assert!(status.check_due(false));
        status.phase = Phase::Checking;
        assert!(!status.check_due(true));
        status.phase = Phase::Idle;
        status.checked = Some(Instant::now());
        assert!(!status.check_due(true));
        status.checked = Some(Instant::now() - MANUAL_INTERVAL);
        assert!(status.check_due(true));
        assert!(!status.check_due(false));
        status.error = Some("check");
        status.checked = Some(Instant::now() - RETRY_INTERVAL);
        assert!(status.check_due(false));
        status.error = None;
        assert!(!status.check_due(false));
        status.checked = Some(Instant::now() - CHECK_INTERVAL);
        assert!(status.check_due(false));
    }

    #[test]
    fn no_arbitrary_install_sources_or_commands() {
        for request in [
            r#"{"action":"install","version":"0.9.2","url":"http://example.test"}"#,
            r#"{"action":"install","path":"test"}"#,
            r#"{"action":"install","version":"0.9.2","command":"bad"}"#,
            r#"{"action":"install"}"#,
            r#"{"action":"check","repository":"example"}"#,
            r#"{"action":"downgrade"}"#,
        ] {
            assert!(serde_json::from_str::<Action>(request).is_err());
        }
    }

    #[test]
    fn activity_and_grace_period_prevent_immediate_restart() {
        let mut status = Status::default();
        assert!(!status.busy());
        status.readers = 1;
        assert!(status.busy());
        status.readers = 0;
        status.last_media = Some(Instant::now());
        assert!(status.busy());
        status.last_media = Some(Instant::now() - PLAYBACK_GRACE);
        assert!(!status.busy());
    }
}
