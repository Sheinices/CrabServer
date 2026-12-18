use std::{
    process::Stdio,
    sync::{Arc, LazyLock},
    time::Duration,
};

use anyhow::{Context, ensure};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, Method, StatusCode},
    routing::get,
};
use serde_json::{Value, json};
use tokio::{io::AsyncReadExt, net::TcpListener, process::Command, sync::Semaphore};
use tokio_util::task::AbortOnDropHandle;

use super::{ApiError, App, Result, media};
use crate::{config::MIB, library::Active, links::hash_id, metainfo::File};

static SLOTS: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(2));

fn command(app: &App) -> Command {
    let path = app.library.args.ffprobe_path.as_deref();
    let mut cmd = Command::new(path.unwrap_or_else(|| std::path::Path::new("ffprobe")));
    cmd.kill_on_drop(true)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

pub async fn available(State(app): State<App>) -> Json<Value> {
    if cfg!(target_os = "android") && app.library.args.ffprobe_path.is_none() {
        return Json(json!({"available": false}));
    }
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        command(&app).arg("-version").stdout(Stdio::null()).status(),
    )
    .await;
    Json(json!({"available": matches!(result, Ok(Ok(status)) if status.success())}))
}

pub async fn probe(
    State(app): State<App>,
    Path((hash, id)): Path<(String, String)>,
) -> Result<Json<Value>> {
    let hash = hash_id(&hash).map_err(ApiError::bad)?;
    let active = app
        .library
        .acquire(&hash)
        .await
        .map_err(|_| ApiError::missing())?;
    let meta = active.metadata().await.map_err(ApiError::timeout)?;
    let id = media::file_id(&meta, Some(&id))?;
    let file = meta.file(id).cloned().ok_or_else(ApiError::missing)?;
    media::check_size(&app, &file)?;
    if !super::playlist::playable(&file) {
        return Err(ApiError::bad("expected an audio or video file"));
    }
    let result = analyze(&app, active, &file).await?;
    Ok(Json(result))
}

pub const INPUT_FORMATS: &str = "matroska,webm,mov,mp4,m4a,3gp,3g2,mj2,mpegts,mpeg,avi,asf,flv,ogg,wav,flac,ac3,eac3,dts,mp3,aac,aiff";

/// Expose one seekable media file for a single child process. The random
/// loopback URL contains no credentials, user-supplied host or local path.
pub struct Input {
    pub url: String,
    _server: AbortOnDropHandle<std::io::Result<()>>,
}

impl Input {
    pub async fn open(
        app: &App,
        active: Arc<Active>,
        file: &File,
        playback: Option<super::security::Access>,
    ) -> Result<Self> {
        let server = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(ApiError::busy)?;
        let path = format!("/{}", uuid::Uuid::new_v4().simple());
        let url = format!(
            "http://{}{path}",
            server.local_addr().map_err(ApiError::busy)?
        );
        let app = app.clone();
        let file = file.clone();
        let route =
            Router::new().route(
                &path,
                get(move |method: Method, headers: HeaderMap| {
                    let app = app.clone();
                    let file = file.clone();
                    let active = active.clone();
                    async move {
                        media::serve_file(&app, active, &file, &method, &headers, playback).await
                    }
                }),
            );
        let task = tokio::spawn(async move { axum::serve(server, route).await });
        Ok(Self {
            url,
            _server: AbortOnDropHandle::new(task),
        })
    }
}

pub async fn analyze(app: &App, active: Arc<Active>, file: &File) -> Result<Value> {
    if cfg!(target_os = "android") && app.library.args.ffprobe_path.is_none() {
        return Err(ApiError::missing());
    }
    let _slot = SLOTS.try_acquire().map_err(ApiError::busy)?;
    let input = Input::open(app, active, file, None).await?;
    let result = tokio::time::timeout(Duration::from_secs(60), inspect(app, &input.url))
        .await
        .map_err(ApiError::timeout)?;
    match result {
        Ok(value) => Ok(value),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            Err(ApiError(
                StatusCode::NOT_FOUND,
                "ffprobe binary not found".into(),
            ))
        }
        Err(error) => Err(ApiError::bad(error)),
    }
}

async fn inspect(app: &App, url: &str) -> anyhow::Result<Value> {
    const MAX_OUTPUT: u64 = 4 * MIB;
    let mut child = command(app)
        .args(["-v", "error", "-max_alloc", "67108864"])
        .args(["-probesize", "8388608", "-analyzeduration", "8000000"])
        .args([
            "-protocol_whitelist",
            "http,tcp",
            "-format_whitelist",
            INPUT_FORMATS,
        ])
        .args([
            "-show_format",
            "-show_streams",
            "-show_chapters",
            "-of",
            "json",
            url,
        ])
        .stdout(Stdio::piped())
        .spawn()?;
    let mut output = Vec::new();
    child
        .stdout
        .take()
        .context("missing ffprobe stdout")?
        .take(MAX_OUTPUT + 1)
        .read_to_end(&mut output)
        .await?;
    ensure!(
        output.len() as u64 <= MAX_OUTPUT,
        "ffprobe output too large"
    );
    ensure!(
        child.wait().await?.success(),
        "ffprobe could not parse the media file"
    );
    let mut value: Value = serde_json::from_slice(&output)?;
    if let Some(format) = value.get_mut("format").and_then(Value::as_object_mut) {
        format.remove("filename");
    }
    Ok(value)
}
