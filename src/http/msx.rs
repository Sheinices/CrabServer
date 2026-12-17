//! Media Station X can open a local catalog by entering the address of the
//! server. Only known hashes and numeric file IDs are placed in play actions.

#[cfg(feature = "msx-files")]
pub(super) mod local;
pub(super) mod remote;

use axum::{
    Extension, Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ApiError, App, Result, decode, media, playlist, security::Access};
use crate::{config::MIB, library::Status, links::hash_id};

const PAGE_SIZE: usize = 60;
const START_KEY: &str = "msx-start";

fn base(app: &App, headers: &HeaderMap) -> String {
    app.library
        .args
        .public_url
        .as_ref()
        .map(|url| url.as_str().trim_end_matches('/').to_owned())
        .unwrap_or_else(|| app.origin(headers))
}

pub async fn start(State(app): State<App>, headers: HeaderMap) -> Result<Json<Value>> {
    let base = base(&app, &headers);
    let mut parameter: String = app.library.store.load(START_KEY)?;
    if parameter.is_empty() {
        parameter = format!("content:{base}/msx/library.json");
    }
    Ok(Json(json!({
        "name": "CrabServer",
        "version": env!("CARGO_PKG_VERSION"),
        "parameter": parameter,
        "welcome": "none",
        "launcher": {"type": "start", "image": format!("{base}/crab.svg")}
    })))
}

pub async fn set_start(
    State(app): State<App>,
    Extension(access): Extension<Access>,
    body: Bytes,
) -> Result<StatusCode> {
    access.require_admin()?;
    app.writable()?;
    let parameter: String = decode(&body)?;
    if parameter.len() > 2048
        || parameter.chars().any(char::is_control)
        || !(parameter.is_empty()
            || parameter.starts_with("content:")
            || parameter.starts_with("menu:"))
    {
        return Err(ApiError::bad(
            "expected a content: or menu: parameter, or an empty string",
        ));
    }
    app.library.store.save(START_KEY, &parameter).await?;
    Ok(StatusCode::OK)
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Params {
    offset: usize,
    hash: String,
}

fn caption(text: &str) -> String {
    // Braces in MSX labels are inline formatting commands.
    text.chars()
        .filter(|c| !c.is_control() && !matches!(c, '{' | '}'))
        .take(180)
        .collect()
}

fn name(item: &Status) -> String {
    let value = [&item.labels.title, &item.name, &item.hash]
        .into_iter()
        .find(|v| !v.trim().is_empty())
        .map_or("", String::as_str);
    caption(value)
}

fn page(
    title: &str,
    url: &str,
    offset: usize,
    entries: impl Iterator<Item = Value>,
    empty: &str,
) -> Json<Value> {
    let mut items: Vec<_> = entries.skip(offset).take(PAGE_SIZE + 1).collect();
    if items.len() > PAGE_SIZE {
        items.truncate(PAGE_SIZE);
        items.push(json!({
            "icon": "navigate-next",
            "title": "Дальше",
            "action": format!("content:{url}?offset={}", offset.saturating_add(PAGE_SIZE))
        }));
    }
    if items.is_empty() {
        items.push(json!({"icon": "info", "title": empty, "action": format!("content:{url}")}));
    }
    Json(json!({
        "type": "list",
        "headline": title,
        "template": {
            "type": "separate",
            "layout": "0,0,4,2",
            "color": "msx-glass",
            "iconSize": "small"
        },
        "items": items
    }))
}

pub async fn catalog(
    State(app): State<App>,
    Query(query): Query<Params>,
    headers: HeaderMap,
) -> Json<Value> {
    let base = base(&app, &headers);
    let items = app.library.list();
    let local = app.has_local_media().then(|| {
        json!({
            "title": "Медиафайлы",
            "icon": "folder",
            "action": format!("content:{base}/msx/local/")
        })
    });
    let entries = items.iter().filter(|item| item.saved).map(|item| {
        json!({
            "title": name(item),
            "icon": "folder",
            "titleFooter": format!("{} МиБ", item.torrent_size.div_ceil(MIB)),
            "action": format!("content:{base}/msx/files/{}", item.hash)
        })
    });
    page(
        "CrabServer",
        &format!("{base}/msx/library.json"),
        query.offset,
        local.into_iter().chain(entries),
        "В библиотеке пока нет раздач",
    )
}

pub async fn files(
    State(app): State<App>,
    Path(hash): Path<String>,
    Query(query): Query<Params>,
    headers: HeaderMap,
) -> Result<Json<Value>> {
    let hash = hash_id(&hash).map_err(ApiError::bad)?;
    let item = app
        .library
        .status(&hash)
        .filter(|item| item.saved)
        .ok_or_else(ApiError::missing)?;
    let active = app
        .library
        .acquire(&hash)
        .await
        .map_err(|_| ApiError::missing())?;
    let meta = active.metadata().await.map_err(ApiError::timeout)?;
    let media_base = app.media_base(&headers);
    let entries = meta
        .files
        .iter()
        .filter(|file| playlist::playable(file) && media::check_size(&app, file).is_ok())
        .map(|file| {
            let video = media::mime(file).starts_with("video/");
            let kind = if video { "video" } else { "audio" };
            let url = playlist::url(&media_base, &hash, file);
            json!({
                "title": caption(file.basename()),
                "titleFooter": format!("{} МиБ", file.length.div_ceil(MIB)),
                "playerLabel": caption(file.basename()),
                "icon": if video { "movie" } else { "music-note" },
                "action": format!("{kind}:{url}")
            })
        });
    let url = format!("{}/msx/files/{hash}", base(&app, &headers));
    Ok(page(
        &name(&item),
        &url,
        query.offset,
        entries,
        "Нет доступных видео или аудиофайлов",
    ))
}

pub async fn saved(State(app): State<App>, Query(query): Query<Params>) -> Json<bool> {
    Json(
        app.library
            .status(&query.hash)
            .is_some_and(|item| item.saved),
    )
}

fn stamp(app: &App, hash: &str) -> (String, &'static str) {
    let Some(item) = app.library.status(hash).filter(|item| !item.in_database()) else {
        return (String::new(), "");
    };
    let color = match item.stat {
        3 => "msx-green",
        4 => "msx-red",
        _ => "msx-yellow",
    };
    let transfer = item.transfer;
    let label = format!(
        "{{ico:north}} {} / {} {{ico:south}} {}",
        transfer.active_peers, transfer.total_peers, transfer.connected_seeders
    );
    (label, color)
}

pub async fn status(
    State(app): State<App>,
    Query(query): Query<Params>,
    headers: HeaderMap,
    body: Bytes,
) -> Json<Value> {
    let data = if !query.hash.is_empty() {
        let (label, color) = stamp(&app, &query.hash);
        let prefix = if color.is_empty() {
            String::new()
        } else {
            format!("{{col:{color}}}")
        };
        json!({"action": format!("player:label:position:{{VALUE}}{{tb}}{{tb}}{prefix}{label}")})
    } else {
        let request = serde_json::from_slice::<Value>(&body).unwrap_or_default();
        let action = request["data"].as_str().unwrap_or_default();
        if action.is_empty() || action.len() > 2048 || action.chars().any(char::is_control) {
            return Json(
                json!({"response": {"status": 400, "text": "Bad Request", "message": "invalid data"}}),
            );
        }
        let hash = action.rsplit(':').next().unwrap_or_default();
        let (label, color) = stamp(&app, hash);
        let mut details = json!({"stamp": label, "stampColor": color});
        if !color.is_empty() {
            details["live"] = json!({
                "type": "airtime",
                "duration": 3000,
                "over": {
                    "action": format!("execute:{}/msx/trn", base(&app, &headers)),
                    "data": action
                }
            });
        }
        json!({"action": action, "data": details})
    };
    Json(json!({"response": {"status": 200, "text": "OK", "data": data}}))
}
