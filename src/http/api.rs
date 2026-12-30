use std::{collections::BTreeMap, fmt::Write, net::IpAddr};

use axum::{
    Extension, Json,
    body::Bytes,
    extract::{Multipart, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    ApiError, App, Result, decode,
    export::{self, Format},
    security::{Access, handoff},
    waf::Action,
};
use crate::{
    VERSION,
    config::MAX_META,
    engine::{PieceState, ReaderState},
    library::Status,
    links::{Source, hash_id},
    metainfo::Labels,
    store::{Preferences, StorageChange, Viewed},
};

#[derive(Deserialize)]
struct Request {
    action: String,
    #[serde(default)]
    hash: String,
    #[serde(default)]
    link: String,
    #[serde(default)]
    save_to_db: bool,
    #[serde(default)]
    file_index: i32,
    player_ip: Option<IpAddr>,
    #[serde(default)]
    timecode: f64,
    sets: Option<Value>,
    title: Option<String>,
    category: Option<String>,
    poster: Option<String>,
    data: Option<String>,
}

impl Request {
    fn into_labels(self) -> Labels {
        Labels {
            title: self.title.unwrap_or_default(),
            category: self.category.unwrap_or_default(),
            poster: self.poster.unwrap_or_default(),
            data: self.data.unwrap_or_default(),
        }
    }

    fn hash(&self) -> Result<String> {
        hash_id(&self.hash).map_err(ApiError::bad)
    }

    fn unknown(&self) -> ApiError {
        ApiError::bad(format!("unknown action: {:?}", self.action))
    }
}

pub async fn torrents(
    State(app): State<App>,
    Extension(access): Extension<Access>,
    Extension(action): Extension<Action>,
    player: Option<Extension<handoff::Source>>,
    body: Bytes,
) -> Result<Response> {
    let req: Request = decode(&body)?;
    action.record(&req.action);
    let library = &app.library;
    if crate::ROUTER_LITE && matches!(req.action.as_str(), "rem" | "set" | "drop_active") {
        access.require_admin()?;
    }
    match req.action.as_str() {
        "list" | "summary" | "get" | "magnet" => {}
        // A web player may finish one playback with drop, which keeps saved entries.
        "add" | "drop" | "playlink" => access.require_library()?,
        _ => access.require_library_control()?,
    }
    let selected = |status: Status| {
        if status.file_stats.is_some()
            && let Some(Extension(source)) = &player
        {
            source.select(&app, &status.hash, None);
        }
        let mut response = Json(status).into_response();
        if library.args.httpauth
            && !library.args.public_media
            && player.is_some()
            && !access.player_only
        {
            response.headers_mut().insert(
                "x-crabserver-playback",
                axum::http::HeaderValue::from_static("ticket-v1"),
            );
        }
        Ok(response)
    };
    match req.action.as_str() {
        "list" => return export::render(&app, Format::Full).await,
        "summary" => return export::render(&app, Format::Summary).await,
        "magnet" => {
            let record = library
                .record(&req.hash()?)?
                .ok_or_else(ApiError::missing)?;
            return Ok(Json(json!({"magnet": record.magnet()})).into_response());
        }
        "add" => {
            app.writable()?;
            app.ensure_enabled()?;
            let _slot = app.imports.try_acquire().map_err(ApiError::busy)?;
            let source = app.resolve_link(&req.link).await.map_err(ApiError::bad)?;
            let save = req.save_to_db;
            let active = library
                .add(source, req.into_labels(), save)
                .await
                .map_err(ApiError::add_torrent)?;
            let status = library.status(&active.hash).ok_or_else(ApiError::missing)?;
            return selected(status);
        }
        "get" => {
            app.ensure_enabled()?;
            let hash = req.hash()?;
            let active = app.acquire(&hash).await?;
            let status = library.status(&active.hash).ok_or_else(ApiError::missing)?;
            return selected(status);
        }
        "playlink" => {
            app.ensure_enabled()?;
            let Some(Extension(source)) = player.filter(|_| !access.player_only) else {
                return Err(ApiError(
                    StatusCode::FORBIDDEN,
                    "playback links are disabled".into(),
                ));
            };
            let link = source
                .issue(&app, &req.hash()?, req.file_index, req.player_ip)
                .await?;
            return Ok(([("cache-control", "no-store")], Json(link)).into_response());
        }
        "set" => {
            app.writable()?;
            let hash = req.hash()?;
            // Editing a title alone must not switch a manual category to auto.
            let keep_category = req.category.is_none();
            let labels = req.into_labels();
            labels.validate().map_err(ApiError::bad)?;
            if !library.contains(&hash) {
                return Err(ApiError::missing());
            }
            library.set_labels(&hash, labels, keep_category).await?;
        }
        "rem" | "drop" => {
            if req.action == "rem" {
                app.writable()?;
            }
            library
                .remove(Some(&req.hash()?), req.action == "drop")
                .await?;
            app.expire_hls();
        }
        "drop_active" => {
            library.remove(None, true).await?;
            app.expire_hls();
        }
        "wipe" => {
            access.require_admin()?;
            app.writable()?;
            library.remove(None, false).await?;
            app.expire_hls();
        }
        _ => return Err(req.unknown()),
    }
    Ok(StatusCode::OK.into_response())
}

pub async fn upload(State(app): State<App>, mut form: Multipart) -> Result<Response> {
    app.writable()?;
    app.ensure_enabled()?;
    let _slot = app.imports.try_acquire().map_err(ApiError::busy)?;
    let mut files = Vec::new();
    let mut labels = Labels::default();
    let mut save = false;
    while let Some(field) = form.next_field().await.map_err(ApiError::bad)? {
        let name = field.name().unwrap_or_default().to_owned();
        if field.file_name().is_some() || name == "file" {
            let bytes = field.bytes().await.map_err(ApiError::bad)?;
            let max_files = if crate::ROUTER_LITE { 1 } else { 32 };
            if files.len() == max_files || bytes.len() > MAX_META {
                return Err(ApiError(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "too many files or file too large".into(),
                ));
            }
            files.push(bytes);
        } else {
            let value = field.text().await.map_err(ApiError::bad)?;
            match name.as_str() {
                "save" | "save_to_db" => save = !matches!(value.as_str(), "0" | "false"),
                "title" => labels.title = value,
                "category" => labels.category = value,
                "poster" => labels.poster = value,
                "data" => labels.data = value,
                _ => {}
            }
        }
    }
    labels.validate().map_err(ApiError::bad)?;
    if files.is_empty() {
        return Err(ApiError::bad("torrent file is missing"));
    }
    let mut statuses = Vec::new();
    let mut error = None;
    for bytes in files {
        let source = match Source::from_bytes(bytes) {
            Ok(source) => source,
            Err(e) => {
                error = Some(e);
                continue;
            }
        };
        let active = app
            .library
            .add(source, labels.clone(), save)
            .await
            .map_err(ApiError::add_torrent)?;
        statuses.push(
            app.library
                .status(&active.hash)
                .ok_or_else(ApiError::missing)?,
        );
    }
    match statuses.len() {
        0 => Err(ApiError::bad(
            error.unwrap_or_else(|| anyhow::anyhow!("no valid files")),
        )),
        1 => Ok(Json(statuses.remove(0)).into_response()),
        _ => Ok(Json(statuses).into_response()),
    }
}

pub async fn viewed(
    State(app): State<App>,
    Extension(access): Extension<Access>,
    Extension(action): Extension<Action>,
    body: Bytes,
) -> Result<Response> {
    let req: Request = decode(&body)?;
    action.record(&req.action);
    let store = &app.library.store;
    if req.action == "list" {
        let filter = if req.hash.is_empty() {
            None
        } else {
            Some(req.hash()?)
        };
        return Ok(Json(store.viewed(filter.as_deref())?).into_response());
    }
    if req.action == "set" {
        access.require_library()?;
    } else {
        access.require_library_control()?;
    }
    app.writable()?;
    let hash = req.hash()?;
    match req.action.as_str() {
        "set" if req.file_index > 0 && req.timecode >= 0.0 => {
            let viewed = Viewed {
                hash,
                file_index: req.file_index,
                timecode: if app.library.settings().track_timecode {
                    req.timecode
                } else {
                    0.0
                },
            };
            store.mark(viewed, false).await?;
        }
        "rem" if req.file_index > 0 || req.file_index == -1 => {
            store.forget(hash, req.file_index).await?;
        }
        "set" | "rem" => return Err(ApiError::bad("invalid file_index or timecode")),
        _ => return Err(req.unknown()),
    }
    // PRISMA parses the success callback as JSON even for a write.
    Ok(Json(json!({"ok": true})).into_response())
}

pub async fn settings(
    State(app): State<App>,
    Extension(access): Extension<Access>,
    Extension(action): Extension<Action>,
    body: Bytes,
) -> Result<Response> {
    let req: Request = decode(&body)?;
    action.record(&req.action);
    if crate::ROUTER_LITE && !matches!(req.action.as_str(), "get" | "defaults") {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            "Lite settings are controlled by OpenWrt".into(),
        ));
    }
    if (access.player_only
        || matches!(
            access.role,
            Some(super::security::Role::User | super::security::Role::Viewer)
        ))
        && !matches!(req.action.as_str(), "get" | "defaults")
    {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            "administrator required".into(),
        ));
    }
    let mut patch = match req.action.as_str() {
        "discovery" => {
            access.require_admin()?;
            let args = &app.library.args;
            let interfaces =
                crate::discovery::interfaces(app.listening_addresses()).unwrap_or_default();
            return Ok(Json(json!({
                "default_hostname": crate::discovery::default_hostname(app.library.instance),
                "fixed_hostname": args.mdns_hostname,
                "fixed_interfaces": args.mdns_interfaces,
                "interfaces": interfaces,
            }))
            .into_response());
        }
        "get" | "defaults" => {
            let values = if req.action == "defaults" && !crate::ROUTER_LITE {
                serde_json::to_value(crate::config::Settings::default())
            } else {
                serde_json::to_value(app.library.settings())
            };
            let mut fields = values.map_err(ApiError::bad)?;
            if !access.admin {
                mask_admin_fields(&mut fields);
            }
            return Ok(Json(fields).into_response());
        }
        "set" => Some(req.sets.ok_or_else(|| ApiError::bad("sets is empty"))?),
        "def" if access.admin => None,
        "def" => {
            Some(serde_json::to_value(crate::config::Settings::default()).map_err(ApiError::bad)?)
        }
        _ => return Err(req.unknown()),
    };
    if !access.admin
        && let Some(fields) = patch.as_mut()
    {
        mask_admin_fields(fields);
    }
    app.writable()?;
    app.library
        .update_settings(patch)
        .await
        .map_err(ApiError::bad)?;
    Ok(StatusCode::OK.into_response())
}

// Only expose playback controls to a TV or a cross-origin web player.
// Full-object updates from these clients must preserve local paths and keys.
fn mask_admin_fields(value: &mut Value) {
    if let Some(fields) = value.as_object_mut() {
        fields.retain(|name, _| {
            matches!(
                name.as_str(),
                "CacheSize"
                    | "ReaderReadAHead"
                    | "PreloadCache"
                    | "AdaptivePreload"
                    | "UseDisk"
                    | "TorrentDisconnectTimeout"
                    | "EnableIPv6"
                    | "DisableTCP"
                    | "DisableUTP"
                    | "DisableDHT"
                    | "DisablePEX"
                    | "DownloadRateLimit"
                    | "ConnectionsLimit"
                    | "EnableLPD"
                    | "LPDIPv6"
                    | "TrackTimecode"
                    | "MergeAllM3U"
                    | "ShowFSActiveTorr"
            )
        });
    }
}

#[derive(Deserialize)]
struct CacheQuery {
    action: String,
    hash: String,
    playback_file: Option<usize>,
    #[serde(default)]
    peers: bool,
}

pub async fn cache(
    State(app): State<App>,
    Extension(access): Extension<Access>,
    Extension(action): Extension<Action>,
    body: Bytes,
) -> Result<Response> {
    let req: CacheQuery = decode(&body)?;
    action.record(&req.action);
    let hash = hash_id(&req.hash).map_err(ApiError::bad)?;
    match req.action.as_str() {
        "get" => match req.playback_file {
            Some(index) => super::stats::playback(&app, &hash, index),
            None => cache_status(&app, hash).await,
        },
        "stats" => {
            if req.peers {
                access.require_admin()?;
            }
            super::stats::snapshot(&app, &hash, req.peers)
        }
        _ => Err(ApiError::bad(format!(
            "unknown cache action: {:?}",
            req.action
        ))),
    }
}

// Serialize directly to the response buffer. Building serde_json::Value for
// every piece and file first would duplicate the full tree on each TV poll.
#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct CacheReport {
    hash: String,
    capacity: u64,
    filled: u64,
    pieces_length: u64,
    pieces_count: u64,
    pieces: BTreeMap<u32, PieceState>,
    readers: Vec<ReaderState>,
    files_count: usize,
    torrent: Status,
}

pub(super) async fn cache_status(app: &App, hash: String) -> Result<Response> {
    let mut status = app.library.status(&hash).ok_or_else(ApiError::missing)?;
    let Some(active) = app.library.active(&hash) else {
        return Ok(Json(json!({})).into_response());
    };
    active.touch();
    if status.file_stats.is_none() {
        return Ok(Json(json!({})).into_response());
    }
    let meta = active.metadata().await?;
    let (capacity, filled, pieces, readers) = if let Some(live) = active.live() {
        let (filled, pieces) = live.cache.snapshot();
        (live.cache.capacity, filled, pieces, live.readers())
    } else {
        let capacity = app.library.settings().capacity(&app.library.args);
        (capacity, 0, BTreeMap::new(), Vec::new())
    };
    // TorrStream reads the current cache size here, including partial pieces
    // but excluding unwritten reservations. Keep explicit preload progress
    // until the player takes over, even when warming the next episode.
    if status.stat == 3 && !readers.iter().any(|reader| reader.background) {
        status.transfer.preloaded_bytes = pieces.values().map(|piece| piece.size).sum();
    }
    Ok(Json(CacheReport {
        hash,
        capacity,
        filled,
        pieces_length: meta.piece_length,
        pieces_count: meta.total.div_ceil(meta.piece_length),
        pieces,
        readers,
        files_count: meta.files.len(),
        torrent: status,
    })
    .into_response())
}

pub async fn stat(State(app): State<App>) -> String {
    let mut out = format!(
        "{VERSION}\nCache: {} bytes\nReserved RAM: {} bytes\n",
        app.library.cache_bytes(),
        app.library.engine.reserved_bytes()
    );
    for torrent in app.library.list() {
        let _ = writeln!(
            out,
            "{} {} | {} | {} bytes, {} peers, {} B/s",
            torrent.hash,
            torrent.labels.title,
            torrent.stat_string,
            torrent.transfer.loaded_size,
            torrent.transfer.active_peers,
            torrent.transfer.download_speed
        );
    }
    out
}

pub async fn magnets(State(app): State<App>) -> Result<Response> {
    export::render(&app, Format::Magnets).await
}

pub async fn media_base(State(app): State<App>, headers: HeaderMap) -> impl IntoResponse {
    (
        [("cache-control", "no-store")],
        Json(json!({"base": app.media_base(&headers)})),
    )
}

pub async fn tmdb(State(app): State<App>, Extension(access): Extension<Access>) -> Json<Value> {
    let mut config = app.library.settings().tmdb_settings.clone();
    if !access.admin
        && let Some(fields) = config.as_object_mut()
    {
        fields.remove("APIKey");
    }
    Json(config)
}

pub async fn storage(State(app): State<App>) -> Result<Json<Preferences>> {
    Ok(Json(app.library.store.load("storage")?))
}

pub async fn update_storage(
    State(app): State<App>,
    Extension(access): Extension<Access>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>> {
    access.require_admin()?;
    app.writable()?;
    let form = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|ty| {
            ty.trim()
                .eq_ignore_ascii_case("application/x-www-form-urlencoded")
        });
    let change: StorageChange = if form {
        let fields = url::form_urlencoded::parse(&body)
            .filter(|(_, value)| !value.is_empty())
            .map(|(key, value)| (key.into_owned(), Value::String(value.into_owned())))
            .collect();
        serde_json::from_value(Value::Object(fields)).map_err(ApiError::bad)?
    } else {
        decode(&body)?
    };
    if change.empty() {
        return Err(ApiError::bad("no storage preferences provided"));
    }
    app.library.store.change_storage(change).await?;
    Ok(Json(json!({"status": "ok"})))
}

#[derive(Deserialize)]
struct PowerRequest {
    enabled: bool,
}

pub async fn power(State(app): State<App>, body: Bytes) -> Result<Json<Value>> {
    app.writable()?;
    let req: PowerRequest = decode(&body)?;
    app.library.set_enabled(req.enabled).await;
    if !req.enabled {
        app.expire_hls();
    }
    Ok(Json(json!({"enabled": app.library.is_enabled()})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShutdownRequest {
    confirm: bool,
}

pub async fn shutdown(State(app): State<App>, body: Bytes) -> Result<StatusCode> {
    app.writable()?;
    let req: ShutdownRequest = decode(&body)?;
    if !req.confirm {
        return Err(ApiError::bad("shutdown confirmation required"));
    }
    app.shutdown.cancel();
    Ok(StatusCode::OK)
}
