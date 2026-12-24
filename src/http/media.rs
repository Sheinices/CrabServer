mod buffers;

use std::{collections::HashMap, io, sync::Arc};

use axum::{
    Extension, Json,
    body::{Body, Bytes},
    extract::{Path, Query, Request, State},
    http::{HeaderMap, Method, StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
};
use futures_util::Stream;
use percent_encoding::percent_decode_str;
use sha1::{Digest, Sha1};

use super::{
    ApiError, App, Result, playlist,
    range::{Part, Plan},
    security::{Access, challenge, handoff},
    waf::Action,
};
use crate::{
    config::MIB,
    engine::{Live, Reader},
    library::Active,
    links::{Source, hash_id},
    metainfo::{File, Labels, Metadata},
    store::Viewed,
};

pub type Params = HashMap<String, String>;

const BUFFER: usize = 64 * 1024;

pub fn file_id(meta: &Metadata, index: Option<&str>) -> Result<usize> {
    if meta.files.len() == 1 {
        return Ok(1);
    }
    index
        .and_then(|s| s.parse().ok())
        .filter(|id| *id != 0)
        .ok_or_else(|| ApiError::bad("index is missing or invalid"))
}

pub fn mime(file: &File) -> &'static str {
    mime_name(file.basename())
}

pub(super) fn mime_name(name: &str) -> &'static str {
    let ext = name
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        "mkv" => "video/x-matroska",
        "mka" => "audio/x-matroska",
        "ts" | "m2ts" | "mts" => "video/mp2t",
        "avi" => "video/x-msvideo",
        "m4v" => "video/mp4",
        "m4a" => "audio/mp4",
        "flac" => "audio/flac",
        "ac3" => "audio/ac3",
        "dts" => "audio/vnd.dts",
        "vtt" => "text/vtt",
        "srt" => "application/x-subrip",
        _ => mime_guess::from_ext(&ext)
            .first_raw()
            .filter(|s| s.starts_with("video/") || s.starts_with("audio/"))
            .unwrap_or("application/octet-stream"),
    }
}

pub fn check_size(app: &App, file: &File) -> Result<()> {
    let max = app.library.args.maxsize;
    if max != 0 && file.length > max {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            format!("file exceeds maximum of {max} bytes"),
        ));
    }
    Ok(())
}

pub async fn play(
    State(app): State<App>,
    Extension(access): Extension<Access>,
    Path((hash, id)): Path<(String, String)>,
    method: Method,
    headers: HeaderMap,
) -> Result<Response> {
    app.ensure_enabled()?;
    let hash = hash_id(&hash).map_err(ApiError::bad)?;
    let active = app.acquire(&hash).await?;
    let meta = active.metadata().await.map_err(ApiError::timeout)?;
    let id = file_id(&meta, Some(&id))?;
    let file = meta.file(id).ok_or_else(ApiError::missing)?;
    serve_file(
        &app,
        active,
        file,
        &method,
        &headers,
        FileUse::Player(access),
    )
    .await
}

pub async fn stream(
    State(app): State<App>,
    Extension(access): Extension<Access>,
    Extension(action): Extension<Action>,
    player: Option<Extension<handoff::Source>>,
    Query(query): Query<Params>,
    request: Request,
) -> Result<Response> {
    app.ensure_enabled()?;
    let Parts {
        method,
        uri,
        headers,
        ..
    } = request.into_parts().0;
    let raw = query
        .get("link")
        .ok_or_else(|| ApiError::bad("link is required"))?;
    // Accept clients that encode the entire magnet twice. Already parsed
    // magnets must retain the escaping of their individual tracker URLs.
    let link = if !raw.contains(':') && raw.contains('%') {
        percent_decode_str(raw).decode_utf8_lossy()
    } else {
        raw.as_str().into()
    };
    let save = query.contains_key("save");
    let play = query.contains_key("play");
    let m3u = query.contains_key("m3u");
    if query.contains_key("stat") {
        action.record("stat");
    } else if m3u {
        action.record("m3u");
    } else if play {
        action.record("play");
    } else if query.contains_key("preload") {
        action.record("preload");
    } else if save {
        action.record("save");
    }
    if access.viewer()
        && (save || !(play || m3u || query.contains_key("stat") || query.contains_key("preload")))
    {
        access.require_library()?;
    }
    let active = if access.guest || access.viewer() || app.library.args.rdb {
        if access.guest && (save || query.contains_key("stat") || (!play && !m3u)) {
            return Ok(challenge());
        }
        if save {
            app.writable()?;
        }
        let source = Source::parse(&link, false).map_err(ApiError::bad)?;
        app.acquire(&source.hash).await?
    } else if !save
        && let Ok(hash) = hash_id(&link)
        && app.library.contains(&hash)
    {
        app.acquire(&hash).await?
    } else {
        let _slot = app.imports.try_acquire().map_err(ApiError::busy)?;
        let source = app.resolve_link(&link).await.map_err(ApiError::bad)?;
        let labels = Labels {
            title: query.get("title").cloned().unwrap_or_default(),
            category: query.get("category").cloned().unwrap_or_default(),
            poster: query.get("poster").cloned().unwrap_or_default(),
            data: String::new(),
        };
        app.library
            .add(source, labels, save)
            .await
            .map_err(ApiError::add_torrent)?
    };
    let meta = active.metadata().await.map_err(ApiError::timeout)?;
    let id = query.get("index").map(String::as_str);
    if query.contains_key("preload") && method != Method::HEAD {
        let index = if id.is_none() && !play {
            1
        } else {
            file_id(&meta, id)?
        };
        let file = meta.file(index).ok_or_else(ApiError::missing)?;
        check_size(&app, file)?;
        let external = query.get("preload").is_some_and(|mode| mode == "external");
        let video = mime(file).starts_with("video/");
        app.library
            .preload_for_player(&active, file.clone(), external, video)
            .await
            .map_err(ApiError::busy)?;
        if let Some(Extension(source)) = player {
            source.select(&app, &active.hash, Some(index));
        }
    }
    if query.contains_key("stat") || (query.contains_key("preload") && !play && !m3u) {
        let status = app
            .library
            .status(&active.hash)
            .ok_or_else(ApiError::missing)?;
        return Ok(Json(status).into_response());
    }
    if m3u {
        return playlist::render(&app, &meta, &query, &uri, &headers, &method);
    }
    if play {
        let file = meta
            .file(file_id(&meta, id)?)
            .ok_or_else(ApiError::missing)?;
        return serve_file(
            &app,
            active,
            file,
            &method,
            &headers,
            FileUse::Player(access),
        )
        .await;
    }
    Ok(StatusCode::OK.into_response())
}

pub fn etag(hash: &str, file: &File) -> String {
    format!("\"{:x}\"", Sha1::digest(format!("{hash}/{}", file.path)))
}

#[derive(Clone, Copy)]
pub(super) enum FileUse {
    Player(Access),
    WebDav(Access),
    #[cfg(any(feature = "external-media", target_os = "android"))]
    Probe,
}

pub(super) async fn serve_file(
    app: &App,
    active: Arc<Active>,
    file: &File,
    method: &Method,
    headers: &HeaderMap,
    usage: FileUse,
) -> Result<Response> {
    check_size(app, file)?;
    let playback = match usage {
        FileUse::Player(access) | FileUse::WebDav(access) => Some(access),
        #[cfg(any(feature = "external-media", target_os = "android"))]
        FileUse::Probe => None,
    };
    let timestamp = app
        .library
        .timestamp(&active.hash)
        .ok_or_else(ApiError::missing)?;
    let tag = etag(&active.hash, file);
    let content_type = mime(file);
    let mut plan = match Plan::build(headers, file.length, content_type, &tag, timestamp) {
        Ok(plan) => plan,
        Err(response) => return Ok(*response),
    };
    plan.headers
        .insert("transfermode.dlna.org", "Streaming".parse().unwrap());
    let settings = app.library.settings();
    plan.headers.insert(
        "x-stream-timeout",
        settings.torrent_disconnect_timeout.into(),
    );
    if headers.contains_key("getcontentfeatures.dlna.org") {
        plan.headers.insert(
            "contentfeatures.dlna.org",
            "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000"
                .parse()
                .unwrap(),
        );
    }
    if content_type == "application/octet-stream" {
        plan.headers
            .insert(header::CONTENT_DISPOSITION, "attachment".parse().unwrap());
    }
    if *method == Method::HEAD || file.length == 0 {
        return Ok(plan.respond(Body::empty()));
    }
    let live = app.library.start(&active).await.map_err(ApiError::busy)?;
    let smart_start = settings.smart_start
        && matches!(usage, FileUse::Player(_))
        && content_type.starts_with("video/");
    let parked = active.prepare_reader(&live, playback.map(|_| file.id));
    let parts = std::mem::take(&mut plan.parts);
    let suffix = std::mem::take(&mut plan.suffix);
    let first = &parts[0].span;
    let length = first.end - first.start;
    let mut reader = live
        .playback_reader(file, first.start, length, parked, smart_start)
        .await
        .map_err(ApiError::busy)?;
    // Read before committing a 200/206 so a dead swarm gets a real error.
    let mut initial = vec![0; length.min(BUFFER as u64) as usize];
    let count = reader.read(&mut initial).await.map_err(ApiError::timeout)?;
    initial.truncate(count);
    if playback.is_some_and(|access| !access.guest && !access.viewer()) && !app.library.args.rdb {
        let viewed = Viewed {
            hash: active.hash.clone(),
            file_index: file.id as i32,
            timecode: 0.0,
        };
        if let Err(error) = app.library.store.mark(viewed, true).await {
            tracing::warn!(%error, "could not mark file as viewed");
        }
    }
    // Players often probe a small header or index with a single Range.
    // Release the reader as soon as the whole response fits in this buffer.
    if parts.len() == 1 && count as u64 == length {
        return Ok(plan.respond(Body::from(initial)));
    }
    let body = payload(
        live,
        file.clone(),
        parts,
        suffix,
        reader,
        Bytes::from(initial),
        smart_start,
    );
    Ok(plan.respond(Body::from_stream(body)))
}

fn payload(
    live: Arc<Live>,
    file: File,
    parts: Vec<Part>,
    suffix: Bytes,
    first: Reader,
    initial: Bytes,
    smart_start: bool,
) -> impl Stream<Item = io::Result<Bytes>> {
    async_stream::try_stream! {
        let mut first = Some((first, initial));
        let buffers = Arc::new(buffers::Pool::default());
        for part in parts {
            if !part.prefix.is_empty() {
                yield part.prefix;
            }
            let mut reader = if let Some((reader, initial)) = first.take() {
                yield initial;
                reader
            } else {
                let span = part.span;
                live.playback_reader(&file, span.start, span.end - span.start, Vec::new(), smart_start)
                    .await
                    .map_err(io::Error::other)?
            };
            while let Some(bytes) = buffers.read(&mut reader).await? {
                yield bytes;
            }
            if !suffix.is_empty() {
                yield Bytes::from_static(b"\r\n");
            }
        }
        if !suffix.is_empty() {
            yield suffix;
        }
    }
}

pub async fn download(
    Path(size): Path<u64>,
    method: Method,
    headers: HeaderMap,
) -> Result<Response> {
    if size > 1_048_576 {
        return Err(ApiError::bad("download too large"));
    }
    let mut plan = match Plan::build(
        &headers,
        size * MIB,
        "application/octet-stream",
        &format!("\"zeros-{size}\""),
        0,
    ) {
        Ok(plan) => plan,
        Err(response) => return Ok(*response),
    };
    if method == Method::HEAD {
        return Ok(plan.respond(Body::empty()));
    }
    let parts = std::mem::take(&mut plan.parts);
    let suffix = std::mem::take(&mut plan.suffix);
    let stream = async_stream::stream! {
        let zeros = Bytes::from_static(&[0; BUFFER]);
        for part in parts {
            yield Ok::<_, io::Error>(part.prefix);
            let mut left = part.span.end - part.span.start;
            while left > 0 {
                let len = left.min(BUFFER as u64);
                yield Ok(zeros.slice(..len as usize));
                left -= len;
            }
            if !suffix.is_empty() {
                yield Ok(Bytes::from_static(b"\r\n"));
            }
        }
        yield Ok(suffix);
    };
    Ok(plan.respond(Body::from_stream(stream)))
}
