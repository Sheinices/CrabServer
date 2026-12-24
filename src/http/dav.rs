//! Read-only WebDAV view of the torrent library. No request path is opened
//! on the host filesystem. File responses share the normal playback cache.

use std::{
    convert::Infallible,
    time::{Duration, UNIX_EPOCH},
};

use axum::{
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use percent_encoding::percent_decode_str;
use quick_xml::{Reader, events::Event};

use super::{ApiError, App, Result, escape, media, playlist};
use crate::library::tree::{self, LookupError, Node};

const ALLOW: &str = "OPTIONS, PROPFIND, HEAD, GET";
const DAV: [(&str, &str); 2] = [("dav", "1"), ("allow", ALLOW)];

impl Node {
    fn properties(&self, href: &str) -> String {
        let display = escape(&self.name);
        let date = UNIX_EPOCH + Duration::from_secs(self.timestamp.min(253402300799));
        let modified = httpdate::fmt_http_date(date);
        let props = if let (Some(file), Some(hash)) = (&self.file, &self.hash) {
            let mime = media::mime(file);
            let etag = media::etag(hash, file);
            let size = file.length;
            format!(
                "<D:resourcetype/><D:getcontenttype>{mime}</D:getcontenttype><D:getcontentlength>{size}</D:getcontentlength><D:getetag>{etag}</D:getetag>"
            )
        } else {
            "<D:resourcetype><D:collection/></D:resourcetype>".to_owned()
        };
        let href = escape(href);
        format!(
            "<D:response><D:href>{href}</D:href><D:propstat><D:prop>\
             <D:displayname>{display}</D:displayname><D:getlastmodified>{modified}</D:getlastmodified>\
             {props}</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"
        )
    }
}

fn parts(uri: &Uri) -> Result<Vec<String>> {
    let tail = uri
        .path()
        .strip_prefix("/dav")
        .ok_or_else(ApiError::missing)?
        .trim_matches('/');
    if tail.is_empty() {
        return Ok(Vec::new());
    }
    let mut path = Vec::new();
    for part in tail.split('/') {
        let name = percent_decode_str(part)
            .decode_utf8()
            .map_err(ApiError::bad)?;
        if matches!(name.as_ref(), "" | "." | "..")
            || name.contains(['/', '\\'])
            || name.chars().any(char::is_control)
        {
            return Err(ApiError::bad("invalid WebDAV path"));
        }
        path.push(name.into_owned());
    }
    Ok(path)
}

fn validate_propfind(body: &[u8]) -> Result<()> {
    if body.is_empty() {
        return Ok(());
    }
    let mut parser = Reader::from_reader(body);
    let mut root = false;
    let mut depth = 0_u8;
    loop {
        let event = parser.read_event().map_err(ApiError::bad)?;
        match event {
            Event::Start(ref tag) | Event::Empty(ref tag) => {
                if depth == 0 {
                    if root || tag.local_name().as_ref() != b"propfind" {
                        return Err(ApiError::bad("invalid PROPFIND"));
                    }
                    root = true;
                }
                if matches!(event, Event::Start(_)) {
                    depth += 1;
                    if depth > 16 {
                        return Err(ApiError::bad("too many XML levels"));
                    }
                }
            }
            Event::End(_) => depth = depth.saturating_sub(1),
            Event::DocType(_) => return Err(ApiError::bad("DTD is unsupported")),
            Event::Eof if root && depth == 0 => return Ok(()),
            Event::Eof => return Err(ApiError::bad("incomplete PROPFIND")),
            _ => {}
        }
    }
}

fn multistatus(path: &[String], node: Node, children: Vec<Node>) -> Response {
    let mut href = String::from("/dav");
    for name in path {
        href.push('/');
        href.push_str(&playlist::encode(name));
    }
    if node.file.is_none() {
        href.push('/');
    }
    let stream = async_stream::stream! {
        yield Ok::<_,Infallible>(Bytes::from_static(br#"<?xml version="1.0" encoding="utf-8"?><D:multistatus xmlns:D="DAV:">"#));
        yield Ok(Bytes::from(node.properties(&href)));
        for child in children {
            let suffix=if child.file.is_none(){"/"}else{""};
            let url=format!("{href}{}{suffix}",playlist::encode(&child.name));
            yield Ok(Bytes::from(child.properties(&url)));
        }
        yield Ok(Bytes::from_static(b"</D:multistatus>"));
    };
    (
        StatusCode::MULTI_STATUS,
        DAV,
        [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
        Body::from_stream(stream),
    )
        .into_response()
}

pub async fn handle(
    State(app): State<App>,
    axum::Extension(access): axum::Extension<super::security::Access>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response> {
    if !app.library.args.webdav {
        return Err(ApiError::missing());
    }
    if method == Method::OPTIONS {
        return Ok((StatusCode::OK, DAV).into_response());
    }
    let propfind = method.as_str() == "PROPFIND";
    if !propfind && method != Method::GET && method != Method::HEAD {
        return Ok((StatusCode::METHOD_NOT_ALLOWED, DAV).into_response());
    }
    let list = if propfind {
        validate_propfind(&body)?;
        match headers
            .get("depth")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("1")
        {
            "0" => false,
            "1" => true,
            _ => {
                return Err(ApiError(
                    StatusCode::FORBIDDEN,
                    "only Depth 0 and 1 are supported".into(),
                ));
            }
        }
    } else {
        false
    };
    let path = parts(&uri)?;
    let (node, mut entries) = tree::lookup(&app.library, &path, list)
        .await
        .map_err(|error| match error {
            LookupError::Missing => ApiError::missing(),
            LookupError::Unavailable(error) => ApiError::timeout(error),
        })?;
    if propfind {
        if !list {
            entries.clear()
        }
        return Ok(multistatus(&path, node, entries));
    }
    let (Some(file), Some(hash)) = (node.file, node.hash) else {
        return Ok((StatusCode::METHOD_NOT_ALLOWED, DAV).into_response());
    };
    let active = app.acquire(&hash).await?;
    media::serve_file(
        &app,
        active,
        &file,
        &method,
        &headers,
        media::FileUse::WebDav(access),
    )
    .await
}
