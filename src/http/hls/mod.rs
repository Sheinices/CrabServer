//! The CrabServer VOD endpoints use GStreamer or FFmpeg. Both read only from
//! a one-file HTTP bridge. GStreamer can reuse a decoder for adjacent segments.

mod encode;
pub mod fragment;
mod info;
mod native;
pub mod playlist;
pub mod settings;

use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use parking_lot::{Mutex, RwLock};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, OnceCell};
use tokio_util::sync::CancellationToken;

use super::{ApiError, App, Result, api, media, probe, security::handoff, subtitles};
use crate::{
    library::{Active, Library},
    links::hash_id,
    metainfo::{File, Labels},
};
use info::Info;
use settings::Config;

struct Probe {
    hash: String,
    index: usize,
    cell: OnceCell<Arc<Info>>,
}

pub(super) struct Hls {
    version: String,
    native: Option<native::Worker>,
    config: RwLock<Config>,
    edits: AsyncMutex<()>,
    probes: Mutex<VecDeque<Arc<Probe>>>,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    workers: native::Workers,
}

struct Session {
    id: String,
    access: super::security::Access,
    generation: uuid::Uuid,
    active: Arc<Active>,
    file: File,
    audio: usize,
    info: Arc<Info>,
    config: Config,
    native: Option<native::Plan>,
    touched: Mutex<Instant>,
    segments: AsyncMutex<fragment::Cache>,
    cancel: CancellationToken,
}

impl Session {
    fn touch(&self) {
        *self.touched.lock() = Instant::now();
        self.active.touch();
    }

    fn duration(&self) -> f64 {
        self.info.duration_ns as f64 / 1e9
    }

    fn sample_rate(&self) -> u32 {
        let track = self
            .info
            .tracks
            .iter()
            .filter(|t| t.r#type == "audio")
            .nth(self.audio);
        let requested = match self.config.sample_rate {
            0 => track
                .map(|t| t.rate)
                .filter(|rate| *rate > 0)
                .unwrap_or(48000),
            value => u64::from(value),
        };
        native::AAC_RATES
            .iter()
            .copied()
            .min_by_key(|rate| requested.abs_diff(u64::from(*rate)))
            .unwrap_or(48000)
    }

    fn count(&self) -> u32 {
        if let Some(bounds) = self.boundaries() {
            return (bounds.len() - 1) as u32;
        }
        segment_count(self.info.duration_ns, self.config.segment_seconds)
    }

    fn boundaries(&self) -> Option<&[u64]> {
        let plan = self.native.as_ref()?;
        (!plan.boundaries.is_empty()).then_some(&plan.boundaries)
    }

    fn start_ns(&self, n: u32) -> u64 {
        if n >= self.count() {
            return self.info.duration_ns;
        }
        if let Some(bounds) = self.boundaries() {
            return bounds[n as usize];
        }
        u64::from(n) * u64::from(self.config.segment_seconds) * 1_000_000_000
    }

    fn seconds(&self, n: u32) -> f64 {
        (self.start_ns(n + 1) - self.start_ns(n)) as f64 / 1e9
    }
}

// Audio padding often extends a container a few milliseconds past the last
// video frame. Keep that tail in the last playable segment.
fn segment_count(duration_ns: u64, seconds: u32) -> u32 {
    let length = u64::from(seconds) * 1_000_000_000;
    let full = duration_ns / length;
    let extra = u64::from(duration_ns % length >= 250_000_000);
    (full + extra).max(1) as u32
}

impl Hls {
    pub fn new(library: &Library) -> anyhow::Result<Self> {
        let native = library
            .args
            .gst
            .then(|| native::Worker::new(&library.args))
            .transpose()?;
        let version = match &native {
            Some(worker) => worker.capabilities.version.clone(),
            None => settings::check_binaries()?,
        };
        let config: Config = library.store.load("hls")?;
        config.validate()?;
        Ok(Self {
            version,
            native,
            config: RwLock::new(config),
            sessions: Mutex::new(HashMap::new()),
            edits: AsyncMutex::new(()),
            probes: Mutex::new(VecDeque::new()),
            workers: native::Workers::new(),
        })
    }

    pub fn expire(&self, library: &Library) {
        self.sessions.lock().retain(|_, entry| {
            let idle = Duration::from_secs(u64::from(entry.config.inactive_minutes) * 60);
            let expired = entry.touched.lock().elapsed() >= idle
                || !library
                    .active(&entry.active.hash)
                    .is_some_and(|active| Arc::ptr_eq(&active, &entry.active));
            if expired {
                entry.cancel.cancel();
            }
            !expired
        });
    }

    fn lookup(&self, id: &str) -> Result<Arc<Session>> {
        let sessions = self.sessions.lock();
        let entry = sessions.get(id).ok_or_else(ApiError::missing)?;
        entry.touch();
        Ok(entry.clone())
    }

    async fn analyze(&self, app: &App, active: &Arc<Active>, file: &File) -> Result<Arc<Info>> {
        let cached = {
            let mut probes = self.probes.lock();
            let position = probes
                .iter()
                .position(|p| p.hash == active.hash && p.index == file.id);
            let cached = position
                .and_then(|idx| probes.remove(idx))
                .unwrap_or_else(|| {
                    Arc::new(Probe {
                        hash: active.hash.clone(),
                        index: file.id,
                        cell: OnceCell::new(),
                    })
                });
            probes.push_front(cached.clone());
            probes.truncate(16);
            cached
        };
        let info = cached
            .cell
            .get_or_try_init(|| async {
                if let Some(worker) = &self.native {
                    let _slot = self.workers.try_acquire().map_err(ApiError::busy)?;
                    return tokio::time::timeout(
                        Duration::from_secs(60),
                        worker.inspect(app, active, file),
                    )
                    .await
                    .map_err(ApiError::timeout)?
                    .map(Arc::new);
                }
                let result = probe::analyze(app, active.clone(), file).await?;
                Info::parse(&result, file.length)
                    .map(Arc::new)
                    .map_err(ApiError::bad)
            })
            .await?;
        Ok(info.clone())
    }

    async fn open(
        &self,
        app: &App,
        hash: &str,
        query: &Options,
        access: super::security::Access,
    ) -> Result<Arc<Session>> {
        let config = self.config.read().clone();
        let mode = if access.viewer() {
            settings::Source::Play
        } else {
            config.source
        };
        let (active, file) = source(app, hash, query, mode).await?;
        let info = self.analyze(app, &active, &file).await?;
        if query.audio >= info.audio_count().max(1) {
            return Err(ApiError::bad("invalid audio index"));
        }
        let id = query.session_id(&active.hash)?;
        let native = self
            .native
            .as_ref()
            .map(|worker| worker.plan(&info, &config))
            .transpose()
            .map_err(ApiError::bad)?;
        let mut sessions = self.sessions.lock();
        if let Some(current) = sessions.get(&id) {
            if current.file.id == file.id
                && current.audio == query.audio
                && Arc::ptr_eq(&current.active, &active)
                && current.config == config
            {
                current.touch();
                return Ok(current.clone());
            }
            current.cancel.cancel();
        } else {
            // Only retire sessions between requests. A busy reader, probe
            // or segment still being served must survive a new viewer.
            while sessions.len() >= config.session_limit() {
                let oldest = sessions
                    .values()
                    .filter(|entry| Arc::strong_count(entry) == 1)
                    .min_by_key(|entry| *entry.touched.lock())
                    .map(|entry| entry.id.clone())
                    .ok_or_else(|| ApiError::busy("all HLS sessions are busy"))?;
                if let Some(previous) = sessions.remove(&oldest) {
                    previous.cancel.cancel();
                }
            }
        }
        let session = Arc::new(Session {
            id: id.clone(),
            access,
            generation: uuid::Uuid::new_v4(),
            active,
            file,
            audio: query.audio,
            native,
            info,
            config,
            segments: AsyncMutex::default(),
            touched: Mutex::new(Instant::now()),
            cancel: app.shutdown.child_token(),
        });
        sessions.insert(id, session.clone());
        Ok(session)
    }
}

pub(super) fn service(app: &App) -> Result<&Hls> {
    app.hls
        .as_ref()
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "HLS is disabled".into()))
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Options {
    #[serde(alias = "id", alias = "fileID")]
    index: Option<usize>,
    audio: usize,
    seconds: u32,
    sid: String,
}

impl Options {
    fn session_id(&self, hash: &str) -> Result<String> {
        if self.sid.is_empty() {
            return Ok(hash.into());
        }
        if self.sid.len() > 64
            || !self
                .sid
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        {
            return Err(ApiError::bad("invalid sid"));
        }
        Ok(format!("{hash}.{}", self.sid))
    }
}

async fn source(
    app: &App,
    hash: &str,
    query: &Options,
    mode: settings::Source,
) -> Result<(Arc<Active>, File)> {
    app.ensure_enabled()?;
    let hash = hash_id(hash).map_err(ApiError::bad)?;
    let id = query
        .index
        .ok_or_else(|| ApiError::bad("index is required"))?;
    let active =
        if mode == settings::Source::Play || app.library.args.rdb || app.library.contains(&hash) {
            app.library
                .acquire(&hash)
                .await
                .map_err(|_| ApiError::missing())?
        } else {
            // Only a validated info hash is accepted here. Never forward a
            // URL or arbitrary input from a /gst path to the worker.
            let _slot = app.imports.try_acquire().map_err(ApiError::busy)?;
            let input = app.resolve_link(&hash).await.map_err(ApiError::bad)?;
            app.library
                .add(input, Labels::default(), false)
                .await
                .map_err(ApiError::bad)?
        };
    let meta = active.metadata().await.map_err(ApiError::timeout)?;
    let file = meta.file(id).cloned().ok_or_else(ApiError::missing)?;
    media::check_size(app, &file)?;
    if !media::mime(&file).starts_with("video/") {
        return Err(ApiError::bad("expected a video file"));
    }
    Ok((active, file))
}

// A segment URL carries the HLS session ID instead of the file index.
// Resolve it using the actual session, never an arbitrary hash prefix.
pub(super) fn player_target(app: &App, item: &str, uri: &Uri) -> Option<(String, usize)> {
    let (id, resource) = item.split_once('/')?;
    if resource == "master.m3u8" {
        let options = Query::<Options>::try_from_uri(uri).ok()?;
        return Some((hash_id(id).ok()?, options.index?));
    }
    if !matches!(resource, "video.m3u8" | "init.mp4")
        && !resource.starts_with("seg/")
        && !resource.starts_with("subs/")
    {
        return None;
    }
    let sessions = app.hls.as_ref()?.sessions.lock();
    let session = sessions.get(id)?;
    Some((session.active.hash.clone(), session.file.id))
}

pub async fn inspect(
    State(app): State<App>,
    axum::Extension(access): axum::Extension<super::security::Access>,
    player: Option<axum::Extension<handoff::Source>>,
    Path(hash): Path<String>,
    Query(query): Query<Options>,
) -> Result<Json<Value>> {
    let hls = service(&app)?;
    let mode = if access.viewer() {
        settings::Source::Play
    } else {
        hls.config.read().source
    };
    let (active, file) = source(&app, &hash, &query, mode).await?;
    let info = hls.analyze(&app, &active, &file).await?;
    if let Some(axum::Extension(source)) = player {
        source.select(&app, &active.hash, Some(file.id));
    }
    Ok(Json(json!(info)))
}

pub async fn heartbeat(
    State(app): State<App>,
    Path(id): Path<String>,
    method: Method,
) -> Result<Response> {
    app.ensure_enabled()?;
    let hls = service(&app)?;
    let hash = {
        let sessions = hls.sessions.lock();
        let entry = sessions
            .get(&id)
            .or_else(|| sessions.values().find(|s| s.active.hash == id))
            .ok_or_else(ApiError::missing)?;
        entry.touch();
        entry.active.hash.clone()
    };
    // The local player only needs to keep its session alive. PRISMA uses
    // GET to obtain the original cache report, including each cached piece.
    if method == Method::HEAD {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    api::cache_status(&app, hash).await
}

pub async fn remove(
    State(app): State<App>,
    identity: Option<axum::Extension<super::security::sessions::Identity>>,
    Query(params): Query<media::Params>,
) -> Result<Json<Value>> {
    let id = params
        .get("hash")
        .or_else(|| params.get("id"))
        .ok_or_else(|| ApiError::bad("missing hash"))?;
    if let Some(axum::Extension(identity)) = identity {
        let released = app.security.finish_hls(&identity, id);
        // A viewer can relinquish their own slot, but cannot stop a shared
        // playback worker. The normal idle timeout reclaims unused workers.
        if identity.role == super::security::Role::Viewer {
            if !released {
                return Err(ApiError::missing());
            }
            return Ok(Json(json!({"success": true})));
        }
    }
    close_session(&app, id).await?;
    Ok(Json(json!({"success": true})))
}

pub(super) async fn close_session(app: &App, id: &str) -> Result<()> {
    let hls = service(app)?;
    let closing = {
        let mut sessions = hls.sessions.lock();
        let entry = sessions.remove(id).ok_or_else(ApiError::missing)?;
        entry.cancel.cancel();
        let hash = &entry.active.hash;
        (!sessions.values().any(|other| other.active.hash == *hash)).then(|| entry.active.clone())
    };
    if let Some(active) = closing {
        app.library.release_idle(&active).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::segment_count;

    #[test]
    fn keeps_short_audio_padding_with_the_last_video_frames() {
        assert_eq!(segment_count(125_000_000, 6), 1);
        assert_eq!(segment_count(23_999_000_000, 6), 4);
        assert_eq!(segment_count(24_000_000_000, 6), 4);
        assert_eq!(segment_count(24_021_000_000, 6), 4);
        assert_eq!(segment_count(24_500_000_000, 6), 5);
    }
}
