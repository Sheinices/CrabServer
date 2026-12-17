use std::{
    collections::BTreeMap,
    net::{IpAddr, SocketAddr},
};

use anyhow::{Context, Result, ensure};
use axum::{
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header, uri::Authority},
    middleware::Next,
    response::{IntoResponse, Response},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use subtle::ConstantTimeEq;

use super::{App, body, waf::Trace};
use crate::library::Library;

pub struct Security {
    accounts: Vec<(String, String)>,
}

#[derive(Clone, Copy)]
pub struct Access {
    pub guest: bool,
    pub admin: bool,
}

impl Access {
    pub fn require_admin(self) -> super::Result<()> {
        if self.admin {
            Ok(())
        } else {
            Err(super::ApiError(
                StatusCode::FORBIDDEN,
                "local administration required".into(),
            ))
        }
    }
}

impl Security {
    pub fn new(library: &Library) -> Result<Self> {
        if let Some(url) = &library.args.public_url {
            ensure!(
                matches!(url.scheme(), "http" | "https")
                    && url.has_host()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none(),
                "--public-url requires an HTTP(S) base URL without credentials or a query"
            );
        }
        let mut accounts = Vec::new();
        if library.args.httpauth {
            let users: BTreeMap<String, String> = if let Some(account) =
                &library.args.embedded_account
            {
                BTreeMap::from([(account.0.clone(), account.1.clone())])
            } else {
                let path = library.args.path.join("accs.db");
                let data = std::fs::read(path).context("--httpauth requires a readable accs.db")?;
                serde_json::from_slice(&data)?
            };
            ensure!(!users.is_empty(), "empty accs.db");
            for (name, password) in users {
                ensure!(
                    !name.is_empty() && !name.contains(':') && !password.is_empty(),
                    "invalid accs.db entry"
                );
                let expected = STANDARD.encode(format!("{name}:{password}"));
                accounts.push((name, expected));
            }
        }
        Ok(Self { accounts })
    }

    fn account(&self, request: &Request) -> Option<&str> {
        let (scheme, token) = request
            .headers()
            .get(header::AUTHORIZATION)?
            .to_str()
            .ok()?
            .split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("basic") {
            return None;
        }
        self.accounts.iter().find_map(|(name, expected)| {
            bool::from(expected.as_bytes().ct_eq(token.as_bytes())).then_some(name.as_str())
        })
    }
}

pub fn challenge() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(
            header::WWW_AUTHENTICATE,
            "Basic realm=\"CrabServer\", charset=\"UTF-8\"",
        )],
    )
        .into_response()
}

pub(super) fn authority(headers: &HeaderMap) -> Option<Authority> {
    let host = headers.get(header::HOST)?.to_str().ok()?;
    if host.contains('@') {
        return None;
    }
    host.parse().ok()
}

fn media(path: &str) -> bool {
    matches!(path, "/stream" | "/playlist")
        || ["/play/", "/stream/", "/playlist/", "/subs/"]
            .iter()
            .any(|s| path.starts_with(s))
}

fn msx_origin(value: &str) -> bool {
    matches!(value, "https://msx.benzac.de" | "http://msx.benzac.de")
}

// Plain HTTP playback for a TV is separate from authentication. Enabling
// --http-media never opens HLS control operations or bypasses a password.
fn hls_media(path: &str) -> bool {
    path.strip_prefix("/gst/")
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(id, item)| !id.is_empty() && !item.is_empty())
}

fn player_route(path: &str) -> bool {
    media(path)
        || matches!(
            path,
            "/" | "/echo"
                | "/version"
                | "/settings"
                | "/viewed"
                | "/torrents"
                | "/cache"
                | "/torrent/upload"
                | "/mediabase"
                | "/playlistall/all.m3u"
                | "/download"
        )
        || ["/gst/", "/ffp/", "/download/"]
            .iter()
            .any(|prefix| path.starts_with(prefix))
}

fn lan(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

fn trusted_host(app: &App, host: &Authority) -> bool {
    let name = host.host().trim_matches(['[', ']']);
    let args = &app.library.args;
    if args
        .public_url
        .as_ref()
        .and_then(|u| u.host_str())
        .is_some_and(|h| h.trim_matches(['[', ']']).eq_ignore_ascii_case(name))
    {
        return true;
    }
    if let Ok(ip) = name.parse::<IpAddr>() {
        return ip.is_loopback()
            || lan(ip)
            || args.ip.contains(&ip)
            || (!args.player_access() && args.ip.iter().any(IpAddr::is_unspecified));
    }
    name.eq_ignore_ascii_case("localhost") || name.to_ascii_lowercase().ends_with(".local")
}

fn origin_allowed(app: &App, path: &str, headers: &HeaderMap, value: &str) -> bool {
    let args = &app.library.args;
    if args.msx
        && msx_origin(value)
        && (path.starts_with("/msx/")
            || path.starts_with("/stream/")
            || path.starts_with("/files/")
            || path == "/crab.svg")
    {
        return true;
    }
    if value == app.origin(headers)
        || args
            .public_url
            .as_ref()
            .is_some_and(|u| u.origin().ascii_serialization() == value)
        || args.origin.iter().any(|s| s == value || s == "*")
    {
        return true;
    }
    if args.http_media
        && !app.secure
        && (media(path) || hls_media(path))
        && let Some(host) = authority(headers)
        && value == format!("https://{}:{}", host.host(), args.sslport)
    {
        return true;
    }
    player_route(path)
        && ((args.player_access() && super::players::known_origin(value, args.lan))
            || (args.lan && app.filter.player_origin(value))
            || args.player_origins.iter().any(|origin| origin == value))
}

fn redirect(app: &App, host: &Authority, uri: &Uri) -> Response {
    let args = &app.library.args;
    let suffix = uri.path_and_query().map_or("/", |path| path.as_str());
    let base = match &args.public_url {
        Some(url) if url.scheme() == "https" => url.as_str().trim_end_matches('/').to_owned(),
        _ if args.sslport == 443 => format!("https://{}", host.host()),
        _ => format!("https://{}:{}", host.host(), args.sslport),
    };
    (
        StatusCode::TEMPORARY_REDIRECT,
        [(header::LOCATION, format!("{base}{suffix}"))],
    )
        .into_response()
}

fn waf_path(path: &str) -> bool {
    path == "/waf" || path.starts_with("/waf/")
}

pub async fn guard(State(app): State<App>, mut request: Request, next: Next) -> Response {
    // Use the actual socket peer, never a caller-provided forwarding header.
    let remote = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|addr| addr.0.ip().to_canonical());
    let private = waf_path(request.uri().path());
    let (mut trace, denial) = Trace::begin(&app.filter, &mut request, remote);
    let mut response = match denial {
        Some(denied) => denied,
        None => authorize(&app, request, next, remote, &mut trace).await,
    };
    if private {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    if trace.robots_disallow {
        response.headers_mut().insert(
            "x-robots-tag",
            HeaderValue::from_static("noindex, nofollow"),
        );
    }
    trace.finish(response.status());
    response
}

async fn authorize(
    app: &App,
    mut request: Request,
    next: Next,
    remote: Option<IpAddr>,
    trace: &mut Trace<'_>,
) -> Response {
    let args = &app.library.args;
    let local = remote.is_some_and(|ip| ip.is_loopback());
    let headers = request.headers();
    if args.player_access() && !local && !remote.is_some_and(lan) {
        trace.reason = Some("network");
        return StatusCode::FORBIDDEN.into_response();
    }
    // HTTP/2 clients send :authority instead of Host.
    if !headers.contains_key(header::HOST)
        && let Some(host) = request.uri().authority()
        && let Ok(value) = HeaderValue::from_str(host.as_str())
    {
        request.headers_mut().insert(header::HOST, value);
    }
    let path = request.uri().path();
    let dlna = path.starts_with("/dlna/");
    let dav = path == "/dav" || path.starts_with("/dav/");
    if !app.library.is_enabled() && (dlna || dav) {
        return (StatusCode::SERVICE_UNAVAILABLE, "server is disabled").into_response();
    }
    if dlna && (!app.library.settings().enable_dlna || (!local && !remote.is_some_and(lan))) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let headers = request.headers();
    let Some(host) = authority(headers) else {
        trace.reason = Some("host");
        return StatusCode::BAD_REQUEST.into_response();
    };
    if !trusted_host(app, &host) {
        trace.reason = Some("host");
        return (StatusCode::FORBIDDEN, "unexpected host").into_response();
    }
    if !app.secure
        && args.force_https
        && !(args.http_media
            && (dlna
                || media(path)
                || hls_media(path)
                || path.starts_with("/playlistall/")
                || path.starts_with("/files/")))
    {
        trace.reason = Some("https");
        return redirect(app, &host, request.uri());
    }
    let origin = headers.get(header::ORIGIN).cloned();
    let preflight = request.method() == Method::OPTIONS
        && headers.contains_key(header::ACCESS_CONTROL_REQUEST_METHOD);
    if let Some(value) = &origin {
        let Ok(value) = value.to_str() else {
            trace.reason = Some("origin");
            return StatusCode::FORBIDDEN.into_response();
        };
        if !origin_allowed(app, path, headers, value)
            && !app.receivers.permits(request.method(), request.uri())
        {
            trace.reason = Some("origin");
            return (StatusCode::FORBIDDEN, "origin is not allowed").into_response();
        }
    }
    let account = app.security.account(&request);
    let guest = !app.security.accounts.is_empty() && account.is_none();
    trace.account = account.map(|name| {
        name.chars()
            .filter(|ch| !ch.is_control())
            .take(64)
            .collect()
    });
    let public = path == "/echo"
        || path == "/robots.txt"
        || (args.public_media && (dlna || media(path)))
        || (args.searchwa
            && (matches!(path, "/search" | "/torznab/search")
                || path.starts_with("/search/")
                || path.starts_with("/torznab/search/")));
    let management = path.starts_with("/shutdown")
        || path == "/power"
        || (path.starts_with("/ssl/") && path != "/ssl/cert")
        || waf_path(path)
        || matches!(path, "/torznab/test" | "/mcp");
    let cross_site = headers
        .get("sec-fetch-site")
        .is_some_and(|value| value == "cross-site");
    let admin = (local || args.httpauth)
        && !guest
        && origin.as_ref().is_none_or(|value| {
            value.as_bytes() == app.origin(headers).as_bytes()
                || args.public_url.as_ref().is_some_and(|url| {
                    value.as_bytes() == url.origin().ascii_serialization().as_bytes()
                })
        })
        && !cross_site;
    trace.admin = admin;
    // Cross-site media tags may omit Origin. Allow playback of a known
    // hash, but never let such a tag import a URL or save a new magnet.
    let msx = args.msx
        && origin
            .as_ref()
            .and_then(|v| v.to_str().ok())
            .is_some_and(msx_origin);
    let unverified_embed = media(path) && ((cross_site && origin.is_none()) || msx);
    let mut response = if preflight {
        StatusCode::NO_CONTENT.into_response()
    } else if guest && !public {
        if headers.contains_key(header::AUTHORIZATION) {
            trace.bad_credentials();
        }
        challenge()
    } else if management && !admin {
        trace.reason = Some("admin_required");
        StatusCode::FORBIDDEN.into_response()
    } else {
        let slots = if matches!(path, "/torrent/upload" | "/ssl/upload") {
            &app.uploads
        } else {
            &app.requests
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            trace.reason = Some("busy");
            return (StatusCode::SERVICE_UNAVAILABLE, "server busy").into_response();
        };
        request.extensions_mut().insert(Access {
            guest: guest || unverified_embed,
            admin,
        });
        if request.method() == Method::POST {
            body::command(next.run(request), slot).await
        } else {
            // Seeking must cancel an in-flight media read immediately.
            body::with_permit(next.run(request).await, slot)
        }
    };
    let headers = response.headers_mut();
    headers.insert(header::SERVER, HeaderValue::from_static("CrabServer"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    if let Some(origin) = origin {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        headers.append(header::VARY, HeaderValue::from_static("Origin"));
        headers.insert(header::ACCESS_CONTROL_EXPOSE_HEADERS, HeaderValue::from_static(
            "Accept-Ranges, Content-Length, Content-Range, ETag, X-Stream-Timeout, X-CrabServer-Version, X-CrabServer-Video, X-CrabServer-Tone-Map"
        ));
        if preflight {
            headers.insert(
                header::ACCESS_CONTROL_ALLOW_METHODS,
                HeaderValue::from_static("GET, HEAD, POST, OPTIONS, PROPFIND"),
            );
            headers.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, HeaderValue::from_static(
                "Authorization, Content-Type, Accept, Range, If-Range, If-None-Match, X-Requested-With, X-Lampa-Origin, Mcp-Protocol-Version, Mcp-Session-Id, Mcp-Method, Mcp-Name, Last-Event-ID"
            ));
            headers.insert(
                "access-control-allow-private-network",
                HeaderValue::from_static("true"),
            );
        }
    }
    response
}
