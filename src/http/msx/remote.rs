//! Optional MSX metadata and poster requests. Never forward a browser's
//! credentials or turn the server into a general-purpose HTTP proxy.

use std::{net::IpAddr, time::Duration};

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
};
use serde_json::Value;
use url::Url;

use super::{ApiError, App, Result};
use crate::{
    config::Args,
    http::body::with_permit,
    links::{checked_request, read_bounded},
};

const TIMEOUT: Duration = Duration::from_secs(12);
const MAX_REPLY: usize = 4 * 1024 * 1024;

fn loopback(url: &Url) -> bool {
    url.host_str()
        .and_then(|host| host.trim_matches(['[', ']']).parse::<IpAddr>().ok())
        .is_some_and(|ip| ip.to_canonical().is_loopback())
}

pub(in crate::http) fn validate(args: &Args) -> anyhow::Result<()> {
    for origin in &args.msx_proxy_origin {
        let local = args.allow_local_sources && loopback(origin);
        anyhow::ensure!(
            args.msx
                && (origin.scheme() == "https" || (local && origin.scheme() == "http"))
                && origin.has_host()
                && origin.username().is_empty()
                && origin.password().is_none()
                && origin.path() == "/"
                && origin.query().is_none()
                && origin.fragment().is_none()
                && (!args.offline || local),
            "--msx-proxy-origin needs --msx and an HTTPS origin without a path, query or credentials"
        );
    }
    Ok(())
}

fn unavailable(_: impl std::fmt::Display) -> ApiError {
    ApiError(StatusCode::BAD_GATEWAY, "MSX source unavailable".into())
}

fn proxy_fields(fields: Vec<(String, String)>) -> Result<(Url, HeaderMap)> {
    let mut url = None;
    let mut headers = HeaderMap::new();
    for (name, value) in fields {
        match name.as_str() {
            "url" if url.is_none() => {
                let target = Url::parse(&value).map_err(ApiError::bad)?;
                if !target.username().is_empty()
                    || target.password().is_some()
                    || target.fragment().is_some()
                {
                    return Err(ApiError::bad("invalid target"));
                }
                url = Some(target);
            }
            "header" => {
                let (name, value) = value
                    .split_once(':')
                    .ok_or_else(|| ApiError::bad("invalid header"))?;
                let key = HeaderName::from_bytes(name.trim().as_bytes()).map_err(ApiError::bad)?;
                if !matches!(
                    key,
                    header::ACCEPT | header::ACCEPT_LANGUAGE | header::CONTENT_TYPE
                ) {
                    return Err(ApiError::bad("unsupported header"));
                }
                headers.insert(
                    key,
                    HeaderValue::from_str(value.trim()).map_err(ApiError::bad)?,
                );
            }
            _ => return Err(ApiError::bad("expected url and optional header fields")),
        }
    }
    let url = url.ok_or_else(|| ApiError::bad("url is required"))?;
    Ok((url, headers))
}

pub(in crate::http) async fn proxy(
    State(app): State<App>,
    method: Method,
    Query(fields): Query<Vec<(String, String)>>,
    body: Bytes,
) -> Result<Response> {
    let args = &app.library.args;
    if args.msx_proxy_origin.is_empty() {
        return Err(ApiError::missing());
    }
    app.ensure_enabled()?;
    let (url, headers) = proxy_fields(fields)?;
    let local = args.allow_local_sources && loopback(&url);
    let own_port = url
        .port_or_known_default()
        .is_some_and(|port| port == app.http_port() || (args.ssl && port == args.sslport));
    if !args
        .msx_proxy_origin
        .iter()
        .any(|allowed| url.origin() == allowed.origin())
        || (local && own_port)
        || (args.offline && !local)
    {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            "MSX origin not allowed".into(),
        ));
    }
    let permit = app
        .msx_requests
        .clone()
        .try_acquire_owned()
        .map_err(ApiError::busy)?;
    let mut request = checked_request(method.clone(), &url, local, TIMEOUT)
        .await
        .map_err(unavailable)?
        .headers(headers);
    if method == Method::POST {
        request = request.body(body);
    }
    let response = request.send().await.map_err(unavailable)?;
    let status = response.status();
    if status.is_redirection() || status == StatusCode::SWITCHING_PROTOCOLS {
        return Err(unavailable("redirect"));
    }
    if !status.is_success() {
        return Ok(status.into_response());
    }
    // Never serve upstream scripts, documents, cookies or redirects under
    // the same origin as the administration interface.
    let mime = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let mime = match mime.as_str() {
        "application/json" | "image/jpeg" | "image/webp" | "image/png" | "image/avif"
        | "image/gif" => mime,
        _ => "text/plain; charset=utf-8".to_owned(),
    };
    let length = response.content_length();
    let data = if method == Method::HEAD {
        Bytes::new()
    } else {
        read_bounded(response, MAX_REPLY)
            .await
            .map_err(unavailable)?
    };
    let mut result = (
        status,
        [
            (header::CONTENT_TYPE, mime.as_str()),
            (header::CACHE_CONTROL, "no-store"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; sandbox; frame-ancestors 'none'",
            ),
        ],
        data,
    )
        .into_response();
    if method == Method::HEAD
        && let Some(n) = length
    {
        result
            .headers_mut()
            .insert(header::CONTENT_LENGTH, n.into());
    }
    Ok(with_permit(result, permit))
}

fn poster(data: &Value) -> Result<Redirect> {
    let url = data["d"][0]["i"]["imageUrl"]
        .as_str()
        .and_then(|value| Url::parse(value).ok())
        .filter(|url| {
            url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
                && url.port().is_none()
                && matches!(
                    url.host_str(),
                    Some(
                        "m.media-amazon.com"
                            | "ia.media-imdb.com"
                            | "images-na.ssl-images-amazon.com"
                    )
                )
        })
        .ok_or_else(ApiError::missing)?;
    Ok(Redirect::temporary(url.as_str()))
}

pub(in crate::http) async fn imdb(
    State(app): State<App>,
    Path(name): Path<String>,
) -> Result<Response> {
    if !app.library.args.msx || app.library.args.offline {
        return Err(ApiError::missing());
    }
    app.ensure_enabled()?;
    let id = name.strip_suffix(".json").unwrap_or(&name);
    let digits = id.strip_prefix("tt").or_else(|| id.strip_prefix("nm"));
    if !digits.is_some_and(|s| (1..=12).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_digit()))
    {
        return Err(ApiError::bad("expected an IMDb ID"));
    }
    let permit = app
        .msx_requests
        .clone()
        .try_acquire_owned()
        .map_err(ApiError::busy)?;
    let url = Url::parse(&format!(
        "https://v2.sg.media-imdb.com/suggestion/h/{id}.json"
    ))
    .map_err(ApiError::bad)?;
    let response = checked_request(Method::GET, &url, false, TIMEOUT)
        .await
        .map_err(unavailable)?
        .send()
        .await
        .map_err(unavailable)?;
    if response.status() == StatusCode::NOT_FOUND {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    let data = read_bounded(response, 512 * 1024)
        .await
        .map_err(unavailable)?;
    let result: Value = serde_json::from_slice(&data).map_err(unavailable)?;
    let response = if id == name {
        poster(&result)?.into_response()
    } else {
        Json(result).into_response()
    };
    Ok(with_permit(response, permit))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn poster_redirect_only_accepts_https_image_hosts() {
        let test = |url| poster(&json!({"d": [{"i": {"imageUrl": url}}]}));
        assert!(test("https://m.media-amazon.com/images/item.jpg").is_ok());
        assert!(test("https://m.media-amazon.com.example.org/item").is_err());
        assert!(test("http://m.media-amazon.com/images/item.jpg").is_err());
        assert!(test("https://u@m.media-amazon.com/").is_err());
        assert!(poster(&json!({"d": []})).is_err());
    }
}
