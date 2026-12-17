//! Optional local media for MSX. All requests start from an open directory
//! capability. Neither a URL nor a stored preference can grant a new root.

mod listing;
mod stream;

use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, ensure};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{Query, State},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::get,
};
use cap_std::{ambient_authority, fs::Dir};
use parking_lot::RwLock;
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use super::{ApiError, App, Params, Result, decode, media};
use crate::http::security::Access;
use crate::library::Library;

const KEY: &str = "msx-files";

#[derive(Serialize, Deserialize)]
struct Selection {
    root: PathBuf,
    folder: Option<PathBuf>,
}

struct Folder {
    path: PathBuf,
    dir: Arc<Dir>,
}

pub(in crate::http) struct Share {
    path: PathBuf,
    root: Arc<Dir>,
    active: RwLock<Option<Folder>>,
    edit: Mutex<()>,
}

impl Share {
    pub(in crate::http) fn new(library: &Library) -> anyhow::Result<Option<Self>> {
        let Some(path) = &library.args.msx_files else {
            return Ok(None);
        };
        let path = path
            .canonicalize()
            .context("missing --msx-files directory")?;
        let data = library.args.path.canonicalize()?;
        ensure!(
            !path.starts_with(&data) && !data.starts_with(&path),
            "keep --msx-files separate from the server data directory"
        );
        let root = Arc::new(Dir::open_ambient_dir(&path, ambient_authority())?);
        let saved: Option<Selection> = library.store.load(KEY)?;
        let folder = match saved.filter(|v| v.root == path) {
            Some(selection) => selection.folder,
            None => Some(PathBuf::new()),
        };
        let active = folder.and_then(|relative| {
            let dir = open_dir(&root, &relative).ok()?;
            Some(Folder {
                path: path.join(relative),
                dir,
            })
        });
        Ok(Some(Self {
            path,
            root,
            active: RwLock::new(active),
            edit: Mutex::new(()),
        }))
    }

    pub(in crate::http) fn available(&self) -> bool {
        self.active.read().is_some()
    }

    fn folder(&self) -> Result<Arc<Dir>> {
        self.active
            .read()
            .as_ref()
            .map(|f| f.dir.clone())
            .ok_or_else(missing)
    }
}

fn missing() -> ApiError {
    ApiError(
        StatusCode::NOT_FOUND,
        "media file or directory not found".into(),
    )
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains(['/', '\\', ':'])
        && !name.chars().any(char::is_control)
}

fn open_dir(root: &Arc<Dir>, path: &Path) -> Result<Arc<Dir>> {
    let mut parent = root.clone();
    for component in path.components() {
        let Component::Normal(name) = component else {
            return Err(missing());
        };
        if !name.to_str().is_some_and(valid_name)
            || !parent
                .symlink_metadata(name)
                .is_ok_and(|info| info.is_dir())
        {
            return Err(missing());
        }
        parent = Arc::new(parent.open_dir(name).map_err(|_| missing())?);
    }
    Ok(parent)
}

async fn selected(
    State(app): State<App>,
    Extension(access): Extension<Access>,
) -> Result<Json<String>> {
    access.require_admin()?;
    let share = app.media_share.as_ref().ok_or_else(missing)?;
    let path = share
        .active
        .read()
        .as_ref()
        .map(|v| v.path.to_string_lossy().into_owned());
    Ok(Json(path.unwrap_or_default()))
}

async fn select(
    State(app): State<App>,
    Extension(access): Extension<Access>,
    body: Bytes,
) -> Result<StatusCode> {
    access.require_admin()?;
    app.writable()?;
    let share = app.media_share.as_ref().ok_or_else(missing)?;
    let raw: String = decode(&body)?;
    let relative = if raw.is_empty() {
        None
    } else {
        let path = Path::new(&raw);
        let relative = if path.is_absolute() {
            path.strip_prefix(&share.path)
                .map_err(|_| ApiError::bad("path outside media directory"))?
        } else if path == Path::new(".") {
            Path::new("")
        } else {
            path
        };
        Some(relative.to_owned())
    };
    let folder = if let Some(path) = relative.clone() {
        let display = share.path.join(&path);
        let root = share.root.clone();
        let dir = tokio::task::spawn_blocking(move || open_dir(&root, &path))
            .await
            .map_err(ApiError::bad)?
            .map_err(|_| ApiError::bad("invalid media directory"))?;
        Some(Folder { path: display, dir })
    } else {
        None
    };
    let _edit = share.edit.lock().await;
    let next = Selection {
        root: share.path.clone(),
        folder: relative,
    };
    app.library.store.save(KEY, &next).await?;
    *share.active.write() = folder;
    Ok(StatusCode::OK)
}

fn url_path(uri: &Uri, prefix: &str) -> Result<PathBuf> {
    let suffix = uri.path().strip_prefix(prefix).ok_or_else(missing)?;
    let raw = percent_decode_str(suffix)
        .decode_utf8()
        .map_err(|_| missing())?;
    let raw = raw.strip_suffix('/').unwrap_or(&raw);
    if raw.is_empty() {
        return Ok(PathBuf::new());
    }
    if raw.len() > 4096 || raw.split('/').any(|name| !valid_name(name)) {
        return Err(missing());
    }
    Ok(PathBuf::from(raw))
}

fn playable(name: &str) -> Option<&'static str> {
    let mime = media::mime_name(name);
    if (mime.starts_with("video/") || mime.starts_with("audio/")) && !mime.contains("mpegurl") {
        Some(mime)
    } else {
        None
    }
}

enum Item {
    Directory(Vec<listing::Entry>),
    File(stream::Media),
}

fn resolve(root: Arc<Dir>, path: &Path, max: u64, directory_only: bool) -> Result<Item> {
    let Some(name) = path.file_name().and_then(|v| v.to_str()) else {
        return Ok(Item::Directory(listing::entries(&root, max)?));
    };
    let parent = open_dir(&root, path.parent().ok_or_else(missing)?)?;
    let meta = parent.symlink_metadata(name).map_err(|_| missing())?;
    if meta.is_dir() {
        let dir = parent.open_dir(name).map_err(|_| missing())?;
        return Ok(Item::Directory(listing::entries(&dir, max)?));
    }
    if directory_only || !meta.is_file() {
        return Err(missing());
    }
    let mime = playable(name).ok_or_else(missing)?;
    let file = parent.open(name).map_err(|_| missing())?.into_std();
    Ok(Item::File(stream::Media::new(file, mime, max)?))
}

async fn serve(
    State(app): State<App>,
    uri: Uri,
    method: Method,
    headers: HeaderMap,
    Query(query): Query<Params>,
) -> Result<Response> {
    let share = app.media_share.as_ref().ok_or_else(missing)?;
    app.ensure_enabled()?;
    let msx = uri.path().starts_with("/msx/local/");
    let prefix = if msx { "/msx/local/" } else { "/files/" };
    let path = url_path(&uri, prefix)?;
    let root = share.folder()?;
    let limit = app.library.args.maxsize;
    let directory = msx || uri.path().ends_with('/');
    let task_path = path.clone();
    let permit = app
        .msx_requests
        .clone()
        .try_acquire_owned()
        .map_err(ApiError::busy)?;
    let item = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        resolve(root, &task_path, limit, directory)
    })
    .await
    .map_err(ApiError::bad)??;
    match item {
        Item::File(file) => Ok(file.serve(&headers, method)),
        Item::Directory(entries) if msx => {
            Ok(listing::catalog(&app, &headers, &path, entries, query.offset).into_response())
        }
        Item::Directory(entries) => Ok(listing::html(&path, entries, query.offset)),
    }
}

pub(in crate::http) fn routes() -> Router<App> {
    Router::new()
        .route("/files", get(selected).post(select))
        .route("/files/", get(serve))
        .route("/files/{*path}", get(serve))
        .route("/msx/local/", get(serve))
        .route("/msx/local/{*path}", get(serve))
}
