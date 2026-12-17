use std::{collections::BTreeMap, fmt::Write};

use axum::{
    extract::{Query, State},
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::Response,
};
use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};
use sha1::{Digest, Sha1};

use super::{
    ApiError, App, Result,
    body::with_permit,
    media::{Params, mime},
    range::Plan,
};
use crate::{
    config::MIB,
    links::hash_id,
    metainfo::{File, Metadata},
};

const PATH: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'/')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'\\')
    .add(b'`')
    .add(b'{')
    .add(b'}');

pub fn encode(value: &str) -> String {
    utf8_percent_encode(value, PATH).to_string()
}

fn clean(value: &str) -> String {
    value.replace(['\n', '\r', '"'], " ")
}

pub fn playable(file: &File) -> bool {
    let kind = mime(file);
    kind.starts_with("video/") || kind.starts_with("audio/")
}

pub fn url(base: &str, hash: &str, file: &File) -> String {
    format!(
        "{base}/stream/{}?link={hash}&index={}&play",
        encode(file.basename()),
        file.id
    )
}

const MAX_PLAYLIST: usize = 16 * MIB as usize;

fn check_length(out: &str) -> Result<()> {
    if out.len() > MAX_PLAYLIST {
        return Err(ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            "playlist exceeds 16 MiB, use a filter or a single torrent".into(),
        ));
    }
    Ok(())
}

fn append_files(
    out: &mut String,
    base: &str,
    hash: &str,
    files: &[File],
    from: usize,
) -> Result<()> {
    // Index sidecars once. Looking through every subtitle for every video
    // becomes expensive in season packs with several language directories.
    let mut sidecars: BTreeMap<&str, Vec<&File>> = BTreeMap::new();
    for file in files {
        if file.path.rsplit_once('.').is_some_and(|(_, ext)| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "srt" | "ssa" | "ass" | "vtt" | "mka" | "ac3" | "dts"
            )
        }) {
            sidecars.entry(file.basename()).or_default().push(file);
        }
    }
    for file in files
        .iter()
        .filter(|file| file.id >= from && playable(file))
    {
        let _ = writeln!(out, "#EXTINF:0,{}", clean(file.basename()));
        if mime(file).starts_with("video/")
            && let Some((name, _)) = file.basename().rsplit_once('.')
        {
            let tracks = sidecars
                .range(name..)
                .take_while(|(path, _)| path.starts_with(name))
                .filter(|(path, _)| path[name.len()..].starts_with(|c: char| !c.is_alphanumeric()))
                .flat_map(|(_, files)| files);
            let mut first = true;
            for slave in tracks {
                if first {
                    out.push_str("#EXTVLCOPT:input-slave=");
                    first = false;
                }
                out.push_str(&url(base, hash, slave));
                out.push('#');
                check_length(out)?;
            }
            if !first {
                out.push('\n');
            }
        }
        let _ = writeln!(out, "{}", url(base, hash, file));
        check_length(out)?;
    }
    Ok(())
}

fn send(mut name: String, list: String, headers: &HeaderMap, method: &Method) -> Response {
    if !name.to_lowercase().ends_with(".m3u") && !name.to_lowercase().ends_with(".m3u8") {
        name.push_str(".m3u");
    }
    let tag = format!("\"{:x}\"", Sha1::digest(list.as_bytes()));
    let mut plan = match Plan::build(headers, list.len() as u64, "audio/x-mpegurl", &tag, 0) {
        Ok(plan) => plan,
        Err(response) => return *response,
    };
    let encoded = encode(&clean(&name).replace(['/', '\\'], "_"));
    if let Ok(value) =
        format!("attachment; filename=\"playlist.m3u\"; filename*=UTF-8''{encoded}").parse()
    {
        plan.headers.insert(header::CONTENT_DISPOSITION, value);
    }
    plan.serve_bytes(list.into(), *method == Method::HEAD)
}

pub fn render(
    app: &App,
    meta: &Metadata,
    params: &Params,
    uri: &Uri,
    headers: &HeaderMap,
    method: &Method,
) -> Result<Response> {
    let slot = app
        .exports
        .clone()
        .try_acquire_owned()
        .map_err(ApiError::busy)?;
    let from = if let Some(index) = params.get("index") {
        index
            .parse::<usize>()
            .ok()
            .filter(|n| *n <= meta.files.len())
            .unwrap_or(1)
    } else if params.contains_key("fromlast") {
        app.library
            .store
            .viewed(Some(&meta.hash))?
            .iter()
            .filter_map(|v| usize::try_from(v.file_index).ok())
            .filter(|&n| n <= meta.files.len())
            .max()
            .unwrap_or(1)
    } else {
        1
    };
    let mut list = String::from("#EXTM3U\n");
    append_files(
        &mut list,
        &app.media_base(headers),
        &meta.hash,
        &meta.files,
        from,
    )?;
    let name = uri
        .path()
        .trim_start_matches('/')
        .split_once('/')
        .map(|(_, tail)| tail)
        .filter(|s| !s.is_empty())
        .unwrap_or(&meta.name);
    let response = send(
        percent_decode_str(name).decode_utf8_lossy().into_owned(),
        list,
        headers,
        method,
    );
    Ok(with_permit(response, slot))
}

pub async fn single(
    State(app): State<App>,
    Query(params): Query<Params>,
    uri: Uri,
    method: Method,
    headers: HeaderMap,
) -> Result<Response> {
    let hash = hash_id(
        params
            .get("hash")
            .ok_or_else(|| ApiError::bad("hash is required"))?,
    )
    .map_err(ApiError::bad)?;
    let active = app
        .library
        .acquire(&hash)
        .await
        .map_err(|_| ApiError::missing())?;
    let meta = active.metadata().await.map_err(ApiError::timeout)?;
    render(&app, &meta, &params, &uri, &headers, &method)
}

pub async fn all(
    State(app): State<App>,
    Query(params): Query<Params>,
    method: Method,
    headers: HeaderMap,
) -> Result<Response> {
    let slot = app
        .exports
        .clone()
        .try_acquire_owned()
        .map_err(ApiError::busy)?;
    let search = params
        .get("search")
        .map(|s| s.to_lowercase())
        .unwrap_or_default();
    let category = params
        .get("category")
        .map(String::as_str)
        .unwrap_or_default();
    let merged = app.library.settings().merge_all_m3u;
    let base = app.media_base(&headers);
    let mut list = String::from("#EXTM3U\n");
    for status in app.library.list() {
        let labels = status.labels;
        let matches = match category {
            "" => true,
            "uncategorized" => labels.category.is_empty(),
            name => name == labels.category,
        };
        if !matches || !labels.title.to_lowercase().contains(&search) {
            continue;
        }
        if merged {
            if let Some(files) = status.file_stats {
                append_files(&mut list, &base, &status.hash, &files, 1)?;
            } else if let Some(bytes) = app.library.store.blob(status.hash.clone()).await? {
                let meta = Metadata::parse(bytes)?;
                append_files(&mut list, &base, &status.hash, &meta.files, 1)?;
            }
        } else {
            list.push_str("#EXTINF:0");
            if !labels.poster.is_empty() {
                let _ = write!(list, " tvg-logo=\"{}\"", clean(&labels.poster));
            }
            let _ = writeln!(list, " type=\"playlist\",{}", clean(&labels.title));
            let _ = writeln!(
                list,
                "{base}/stream/{}.m3u?link={}&m3u&fn=file.m3u",
                encode(&labels.title),
                status.hash
            );
            check_length(&list)?;
        }
    }
    let response = send("all.m3u".into(), list, &headers, &method);
    Ok(with_permit(response, slot))
}
