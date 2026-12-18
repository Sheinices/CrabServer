//! The browser requests a version, never a URL, file name, executable or command.
mod archive;
mod install;
mod release;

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
use install::Target;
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

pub(crate) struct Updater {
    current: Version,
    target: Option<Target>,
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
        let target = if desktop
            && !args.rdb
            && args.port != 0
            && args.trusted_proxy.is_none()
            && args.public_url.is_none()
        {
            Target::current(args.gst, args.gst_worker.is_some())
        } else {
            None
        };
        let mut status = Status::default();
        if install::recovered() {
            status.error = Some("restored");
            status.checked = Some(Instant::now());
        }
        Some(Arc::new(Self {
            current: Version::parse(env!("CARGO_PKG_VERSION")).ok()?,
            target,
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

    fn view(&self, local: bool) -> Json<Value> {
        let status = self.status.lock();
        let release = status.release.as_ref();
        Json(json!({
            "current": self.current.to_string(),
            "latest": release.map(|r| r.version.to_string()),
            "available": release.is_some_and(|r| r.version > self.current),
            "installable": local && self.target.is_some(),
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
        let worker = self.target.as_ref().is_some_and(|target| target.worker);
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
        let target = self.target.clone().ok_or_else(forbidden)?;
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
                        let mut status = updates.status.lock();
                        if !cancel.is_cancelled() {
                            status.error = Some(if status.phase == Phase::Downloading {
                                "download"
                            } else {
                                "verify"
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
        let prepared = target
            .prepare(release.clone(), |received| {
                let mut status = self.status.lock();
                if !cancel.is_cancelled() {
                    status.bytes = received;
                    if received == release.size {
                        status.phase = Phase::Verifying;
                    }
                }
            })
            .await?;
        loop {
            let in_use = app.library.playback_active();
            {
                let mut status = self.status.lock();
                if cancel.is_cancelled() || app.shutdown.is_cancelled() {
                    return Ok(());
                }
                if !in_use && !status.busy() {
                    status.phase = Phase::Restarting;
                    status.prepared = Some(prepared);
                    break;
                }
                status.phase = Phase::Waiting;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        // Keep status visible for one poll before the old listeners drain.
        tokio::time::sleep(Duration::from_secs(2)).await;
        app.shutdown.cancel();
        Ok(())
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
        "requires a local desktop administrator".into(),
    )
}

fn direct(app: &App, peer: SocketAddr, headers: &HeaderMap) -> bool {
    let Some(host) = security::authority(headers) else {
        return false;
    };
    let port = if app.secure {
        app.library.args.sslport
    } else {
        app.http_port()
    };
    peer.ip().to_canonical().is_loopback()
        && matches!(host.host(), "127.0.0.1" | "[::1]" | "localhost")
        && host.port_u16().unwrap_or(if app.secure { 443 } else { 80 }) == port
        && !headers.contains_key("forwarded")
        && !headers.contains_key("x-forwarded-for")
        && !headers.contains_key("x-forwarded-host")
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
    Ok(manager(&app, access)?.view(direct(&app, peer, &headers)))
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
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>> {
    let updates = manager(&app, access)?;
    let local = direct(&app, peer, &headers);
    let action: Action = decode(&body)?;
    if !matches!(action, Action::Check { .. })
        && (!local
            || !headers
                .get(header::ORIGIN)
                .is_some_and(|v| v.as_bytes() == app.origin(&headers).as_bytes())
            || headers
                .get("sec-fetch-site")
                .is_some_and(|v| v != "same-origin"))
    {
        return Err(forbidden());
    }
    match action {
        Action::Check { manual } => updates.check(manual),
        Action::Install { version } => updates.install(app.clone(), &version)?,
        Action::Cancel => updates.cancel()?,
    }
    Ok(updates.view(local))
}
