use std::{fmt::Write, path::Path};

use axum::{
    Json,
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Response},
};
use cap_std::fs::Dir;
use serde_json::{Value, json};

use super::{ApiError, App, Result, missing, playable, valid_name};
use crate::{
    config::MIB,
    http::{
        escape,
        msx::{PAGE_SIZE, base, caption, page},
        playlist::encode,
    },
};

pub(super) struct Entry {
    name: String,
    size: u64,
    kind: &'static str,
}

pub(super) fn entries(dir: &Dir, max: u64) -> Result<Vec<Entry>> {
    let mut list = Vec::new();
    for (number, entry) in dir.entries().map_err(|_| missing())?.enumerate() {
        if number >= 10000 {
            return Err(ApiError(
                StatusCode::PAYLOAD_TOO_LARGE,
                "too many directory entries".into(),
            ));
        }
        let Ok(entry) = entry else { continue };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !valid_name(&name) {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let (kind, size) = if file_type.is_dir() {
            ("folder", 0)
        } else if file_type.is_file() {
            let Some(mime) = playable(&name) else {
                continue;
            };
            let Ok(info) = entry.metadata() else { continue };
            if max > 0 && info.len() > max {
                continue;
            }
            let kind = if mime.starts_with("video/") {
                "video"
            } else {
                "audio"
            };
            (kind, info.len())
        } else {
            continue;
        };
        list.push(Entry { name, size, kind });
    }
    list.sort_by_cached_key(|e| (e.kind != "folder", e.name.to_lowercase()));
    Ok(list)
}

fn prefix(path: &Path) -> String {
    let mut url = String::new();
    for name in path {
        url.push_str(&encode(&name.to_string_lossy()));
        url.push('/');
    }
    url
}

pub(super) fn catalog(
    app: &App,
    headers: &HeaderMap,
    path: &Path,
    entries: Vec<Entry>,
    offset: usize,
) -> Json<Value> {
    let dir = prefix(path);
    let list = format!("{}/msx/local/{dir}", base(app, headers));
    let media = format!("{}/files/{dir}", app.media_base(headers));
    let title = path
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or("Медиафайлы");
    let items = entries.iter().map(|entry| {
        let name = encode(&entry.name);
        let title = caption(&entry.name);
        if entry.kind == "folder" {
            return json!({
                "title": title,
                "icon": "folder",
                "action": format!("content:{list}{name}/")
            });
        }
        json!({
            "title": title,
            "playerLabel": title,
            "titleFooter": format!("{} МиБ", entry.size.div_ceil(MIB)),
            "icon": if entry.kind == "video" { "movie" } else { "music-note" },
            "action": format!("{}:{media}{name}", entry.kind)
        })
    });
    page(
        &caption(title),
        &list,
        offset,
        items,
        "Нет доступных файлов",
    )
}

pub(super) fn html(path: &Path, entries: Vec<Entry>, offset: usize) -> Response {
    let dir = prefix(path);
    let title = escape(&path.to_string_lossy());
    let mut html = format!(
        r#"<!doctype html><html lang="ru"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>CrabServer</title><h1>Медиафайлы /{title}</h1><ul>"#
    );
    if let Some(parent) = path.parent() {
        let _ = write!(
            html,
            r#"<li><a href="/files/{}">..</a></li>"#,
            escape(&prefix(parent))
        );
    }
    let more = entries.len() > offset.saturating_add(PAGE_SIZE);
    for entry in entries.into_iter().skip(offset).take(PAGE_SIZE) {
        let suffix = if entry.kind == "folder" { "/" } else { "" };
        let target = escape(&format!("{dir}{}", encode(&entry.name)));
        let name = escape(&entry.name);
        let _ = write!(
            html,
            r#"<li><a href="/files/{target}{suffix}">{name}{suffix}</a></li>"#
        );
    }
    if more {
        let _ = write!(
            html,
            r#"<li><a href="?offset={}">Дальше</a></li>"#,
            offset + PAGE_SIZE
        );
    }
    html.push_str("</ul></html>");
    (
        [
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; base-uri 'none'; frame-ancestors 'none'",
            ),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Html(html),
    )
        .into_response()
}
