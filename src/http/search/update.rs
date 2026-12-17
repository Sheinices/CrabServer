//! Fetch RuTor snapshots separately from searches. A failed or cancelled
//! download must leave the current file readable by concurrent searches.

use std::{
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use axum::{Extension, Json, extract::State};
use parking_lot::Mutex;
use reqwest::header::LOCATION;
use serde::Serialize;
use tempfile::NamedTempFile;
use tokio::{
    io::AsyncWriteExt,
    sync::{Notify, Semaphore},
    time::{sleep, timeout},
};
use url::Url;

use super::rutor;
use crate::{
    config::{Args, Settings},
    http::{ApiError, App, security::Access},
    links::get_with_timeout,
};

const PERIOD: Duration = Duration::from_secs(3 * 60 * 60);
const RETRY: Duration = Duration::from_secs(15 * 60);
const DEADLINE: Duration = Duration::from_secs(5 * 60);
const MAX_FILE: u64 = 128 * 1024 * 1024;

#[derive(Clone, Copy, Default, Serialize)]
pub(in crate::http) struct Status {
    bytes: u64,
    updated: Option<u64>,
    records: Option<usize>,
    busy: bool,
    failed: bool,
}

impl Status {
    fn inspect(path: &Path) -> Self {
        let Ok(meta) = path.metadata() else {
            return Self::default();
        };
        Self {
            bytes: meta.len(),
            updated: meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|age| age.as_secs()),
            ..Default::default()
        }
    }

    fn delay(self) -> Duration {
        let Some(updated) = self.updated.filter(|_| self.bytes > 0) else {
            return Duration::ZERO;
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        PERIOD.saturating_sub(now.saturating_sub(Duration::from_secs(updated)))
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Plan {
    url: String,
    automatic: bool,
}

impl Plan {
    fn current(settings: &Settings) -> Option<Self> {
        settings.enable_rutor_search.then(|| Self {
            url: settings.rutor_url.clone(),
            automatic: settings.rutor_auto_update,
        })
    }
}

pub(in crate::http) struct Updates {
    state: Mutex<Status>,
    requested: Mutex<Option<Plan>>,
    wake: Notify,
    // If a task is cancelled during validation its blocking work may still
    // be finishing. Keep at most one validator alive in that case as well.
    validator: Arc<Semaphore>,
}

impl Updates {
    pub(in crate::http) fn new(dir: &Path) -> Self {
        Self {
            state: Mutex::new(Status::inspect(&dir.join("rutor.ls"))),
            requested: Mutex::new(None),
            wake: Notify::new(),
            validator: Arc::new(Semaphore::new(1)),
        }
    }

    pub(in crate::http) fn status(&self) -> Status {
        let mut status = *self.state.lock();
        status.busy |= self.requested.lock().is_some();
        status
    }
}

pub(in crate::http) async fn request_update(
    State(app): State<App>,
    Extension(access): Extension<Access>,
) -> crate::http::Result<Json<Status>> {
    access.require_admin()?;
    app.writable()?;
    if app.library.args.offline {
        return Err(ApiError::bad("Обновление недоступно в режиме --offline"));
    }
    let plan = Plan::current(&app.library.settings())
        .ok_or_else(|| ApiError::bad("Сначала включите поиск RuTor"))?;
    let updates = &app.rutor_updates;
    if !updates.status().busy {
        *updates.requested.lock() = Some(plan);
        updates.wake.notify_one();
    }
    Ok(Json(updates.status()))
}

impl App {
    pub(crate) async fn watch_rutor(self) {
        let args = &self.library.args;
        if args.offline || args.rdb {
            return;
        }
        let updates = &self.rutor_updates;
        let mut settings = self.library.subscribe();
        let mut delay = updates.status().delay();
        loop {
            let plan = Plan::current(&settings.borrow_and_update());
            let auto = plan.as_ref().is_some_and(|p| p.automatic);
            let changed = settings.wait_for(|next| Plan::current(next) != plan);
            tokio::select! {
                result = changed => {
                    if result.is_err() {
                        return;
                    }
                    delay = Duration::ZERO;
                    continue;
                }
                _ = updates.wake.notified() => {
                    if updates.requested.lock().take() != plan {
                        continue;
                    }
                }
                _ = sleep(delay), if auto => {}
            }
            let Some(plan) = plan else { continue };
            updates.state.lock().busy = true;
            let source = &plan.url;
            let download = download(args, source, updates.validator.clone());
            let pending = tokio::select! {
                _ = settings.wait_for(|s| Plan::current(s).as_ref() != Some(&plan)) => {
                    updates.state.lock().busy = false;
                    delay = Duration::ZERO;
                    continue;
                }
                result = timeout(DEADLINE, download) => result,
            };

            // Hold the settings read guard across the atomic rename so that
            // an obsolete URL can never replace a newly configured source.
            let current = settings.borrow();
            if Plan::current(&current).as_ref() != Some(&plan) {
                updates.state.lock().busy = false;
                delay = Duration::ZERO;
                continue;
            }
            let result = pending
                .context("catalog timeout")
                .and_then(|result| result)
                .and_then(|snapshot| snapshot.install(&args.path.join("rutor.ls")));
            match result {
                Ok(status) => {
                    tracing::info!(records = ?status.records, "RuTor catalog updated");
                    *updates.state.lock() = status;
                    delay = PERIOD;
                }
                Err(_) => {
                    // The URL may contain a private token.
                    tracing::warn!("RuTor update failed, keeping the previous catalog");
                    let mut status = updates.state.lock();
                    status.busy = false;
                    status.failed = true;
                    delay = RETRY;
                }
            }
        }
    }
}

struct Snapshot {
    file: NamedTempFile,
    records: usize,
}

impl Snapshot {
    fn install(self, path: &Path) -> Result<Status> {
        self.file.persist(path)?;
        Ok(Status {
            records: Some(self.records),
            ..Status::inspect(path)
        })
    }
}

async fn fetch(mut url: Url, allow_local: bool) -> Result<reqwest::Response> {
    for _ in 0..=5 {
        let response = get_with_timeout(&url, allow_local, DEADLINE).await?;
        if response.status().is_redirection() {
            let location = response
                .headers()
                .get(LOCATION)
                .context("missing redirect")?;
            let next = url.join(location.to_str()?)?;
            ensure!(
                url.scheme() != "https" || next.scheme() == "https",
                "insecure redirect"
            );
            url = next;
            continue;
        }
        ensure!(
            response.status() == reqwest::StatusCode::OK,
            "unexpected catalog response"
        );
        return Ok(response);
    }
    bail!("too many redirects")
}

async fn download(args: &Args, source: &str, validator: Arc<Semaphore>) -> Result<Snapshot> {
    let mut response = fetch(Url::parse(source)?, args.allow_local_sources).await?;
    ensure!(
        response.content_length().unwrap_or(0) <= MAX_FILE,
        "catalog too large"
    );
    let file = tempfile::Builder::new()
        .prefix(".rutor-")
        .tempfile_in(&args.path)?;
    let mut output = tokio::fs::File::from_std(file.reopen()?);
    let mut size = 0u64;
    while let Some(chunk) = response.chunk().await? {
        size += chunk.len() as u64;
        ensure!(size <= MAX_FILE, "catalog too large");
        output.write_all(&chunk).await?;
    }
    output.flush().await?;
    output.sync_all().await?;
    drop(output);
    let slot = validator.acquire_owned().await?;
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        let records = rutor::validate(file.path())?;
        Ok(Snapshot { file, records })
    })
    .await?
}
