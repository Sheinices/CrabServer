mod accounts;
pub(super) mod control;
mod factor;
pub(super) mod handoff;
#[cfg(feature = "router-lite")]
mod lite;
pub(super) mod sessions;
mod streams;

use std::net::{IpAddr, SocketAddr};

use axum::{
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header, uri::Authority},
    middleware::Next,
    response::{IntoResponse, Redirect, Response},
};

use super::{App, body, waf::Trace};
use crate::config::LanGuests;
pub(super) use accounts::Role;
pub(super) use accounts::hash_password;
#[cfg(feature = "router-lite")]
pub use lite::init_lite;
pub(super) use sessions::Security;
use sessions::{Client, Kind};

#[derive(Clone, Copy)]
pub struct Access {
    pub guest: bool,
    pub admin: bool,
    pub role: Option<Role>,
    pub player_only: bool,
}

impl Access {
    pub fn viewer(self) -> bool {
        self.role == Some(Role::Viewer)
    }

    pub fn require_library(self) -> super::Result<()> {
        if self.viewer() {
            Err(sessions::forbidden())
        } else {
            Ok(())
        }
    }

    pub fn require_library_control(self) -> super::Result<()> {
        if self.player_only {
            return Err(sessions::forbidden());
        }
        self.require_library()
    }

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

// Only the embedded UI and the playback API are public in an open LAN panel.
// In particular, do not expose WebDAV, search, integrations or account APIs.
fn viewing_panel(path: &str) -> bool {
    player_route(path)
        || matches!(
            path,
            "/index.html"
                | "/crab.svg"
                | "/logo.png"
                | "/favicon.ico"
                | "/favicon.png"
                | "/tmdb.svg"
                | "/stat"
                | "/docs"
                | "/docs/"
        )
        || (path.matches('/').count() == 1 && (path.ends_with(".js") || path.ends_with(".css")))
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

pub(super) fn is_panel_origin(app: &App, headers: &HeaderMap, value: &[u8]) -> bool {
    value == app.origin(headers).as_bytes()
        || app
            .library
            .args
            .public_url
            .as_ref()
            .is_some_and(|url| value == url.origin().ascii_serialization().as_bytes())
}

// A sibling port or subdomain is still a different origin. Native clients
// such as CrabPlay can omit all browser headers. Never infer panel access
// from loopback when a browser identifies a different caller.
fn foreign_post(app: &App, headers: &HeaderMap) -> bool {
    if headers.contains_key("x-lampa-origin")
        || headers
            .get_all("sec-fetch-site")
            .iter()
            .any(|site| site != "same-origin")
    {
        return true;
    }
    if !headers.contains_key(header::ORIGIN)
        && !headers.contains_key("sec-fetch-site")
        && (headers.contains_key("sec-fetch-mode") || headers.contains_key("sec-fetch-dest"))
    {
        return true;
    }
    headers.get_all(header::REFERER).iter().any(|value| {
        let Some(url) = value.to_str().ok().and_then(|s| url::Url::parse(s).ok()) else {
            return true;
        };
        !is_panel_origin(app, headers, url.origin().ascii_serialization().as_bytes())
    })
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
    if is_panel_origin(app, headers, value.as_bytes())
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
    if !player_route(path) {
        return false;
    }
    if app.web_players_enabled() {
        app.filter.player_origin(value)
    } else {
        args.player_origins.iter().any(|origin| origin == value)
    }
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

pub(super) fn secure_cookie(app: &App) -> bool {
    app.secure
        || app
            .library
            .args
            .public_url
            .as_ref()
            .is_some_and(|url| url.scheme() == "https")
}

fn login_asset(path: &str) -> bool {
    matches!(
        path,
        "/login" | "/login.css" | "/login.js" | "/login/logo.png" | "/auth/login"
    )
}

fn panel_navigation(request: &Request) -> bool {
    matches!(request.uri().path(), "/" | "/index.html")
        && request.method() == Method::GET
        && request
            .headers()
            .get(header::ACCEPT)
            .is_some_and(|v| v.to_str().is_ok_and(|s| s.contains("text/html")))
}

fn login_required(request: &Request) -> Response {
    if panel_navigation(request) {
        return Redirect::to("/login").into_response();
    }
    if request.headers().contains_key("x-crabserver-panel") {
        return sessions::unauthorized().into_response();
    }
    challenge()
}

fn client_address(request: &Request, proxy: Option<IpAddr>) -> Option<IpAddr> {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|addr| addr.0.ip().to_canonical())?;
    if Some(peer) == proxy.map(|ip| ip.to_canonical()) {
        // The configured proxy must replace this field. Do not select an
        // address from a forwarded chain or accept multiple field lines.
        let mut values = request.headers().get_all("x-real-ip").iter();
        if let Some(value) = values.next()
            && values.next().is_none()
            && let Ok(text) = value.to_str()
            && let Ok(ip) = text.parse::<IpAddr>()
        {
            let ip = ip.to_canonical();
            if !ip.is_unspecified() && !ip.is_multicast() && !ip.is_loopback() {
                return Some(ip);
            }
        }
    }
    Some(peer)
}

pub async fn guard(State(app): State<App>, mut request: Request, next: Next) -> Response {
    let remote = client_address(&request, app.library.args.trusted_proxy);
    let path = request.uri().path();
    let private = waf_path(path)
        || login_asset(path)
        || matches!(path, "/auth/logout" | "/security" | "/version" | "/updates")
        || (app.security.enabled && matches!(path, "/" | "/index.html"));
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
    if let Some(reason) = response.extensions().get::<super::CapacityReason>() {
        trace.reason = Some(reason.0);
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
    let plain_player = !app.secure && !args.http_players.is_empty();
    let player_network =
        remote.is_some_and(|ip| args.http_players.iter().any(|net| net.contains(&ip)));
    if plain_player && !player_network {
        trace.reason = Some("network");
        return StatusCode::FORBIDDEN.into_response();
    }
    let headers = request.headers();
    if (args.player_access() || args.embedded.is_some()) && !local && !remote.is_some_and(lan) {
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
    if plain_player {
        if panel_navigation(&request) {
            trace.reason = Some("https");
            return redirect(app, &host, request.uri());
        }
        if !player_route(path) || headers.contains_key("x-crabserver-panel") {
            trace.reason = Some("https");
            return StatusCode::FORBIDDEN.into_response();
        }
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
        if headers.get_all(header::ORIGIN).iter().nth(1).is_some() {
            trace.reason = Some("origin");
            return StatusCode::FORBIDDEN.into_response();
        }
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
    let client = Client {
        ip: remote,
        agent: trace.client_name(),
    };
    let own_origin = origin
        .as_ref()
        .is_none_or(|value| is_panel_origin(app, headers, value.as_bytes()));
    let cross_site = headers
        .get("sec-fetch-site")
        .is_some_and(|v| v == "cross-site");
    let foreign = !own_origin
        || cross_site
        || (request.method() == Method::POST && foreign_post(app, headers));
    let security_path = matches!(
        path,
        "/security" | "/auth/login" | "/auth/logout" | "/updates" | "/shutdown"
    );
    if security_path && foreign {
        trace.reason = Some("origin");
        return StatusCode::FORBIDDEN.into_response();
    }
    if security_path
        && request.method() == Method::POST
        && !headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(';')
                    .next()
                    .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/json"))
            })
    {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    // Only an explicitly configured LAN client retains the legacy, limited
    // settings API. Adding a site in WAF grants playback access only.
    let legacy_settings = path == "/settings"
        && args.player_access()
        && origin.as_ref().is_some_and(|value| {
            args.player_origins
                .iter()
                .any(|site| site.as_bytes() == value.as_bytes())
        });
    let player_only = plain_player || (foreign && !legacy_settings);
    // A site that can reach the player API must supply its own credentials.
    // Never borrow the panel's cookie, even on the HTTPS listener.
    let has_credentials = headers.contains_key(header::AUTHORIZATION);
    let mut identity =
        if preflight || login_asset(path) || ((foreign || plain_player) && !has_credentials) {
            None
        } else {
            match app
                .security
                .authenticate(headers, client, secure_cookie(app))
                .await
            {
                Ok(value) => value,
                Err(error) => return error.into_response(),
            }
        };
    // Without a valid X-Real-IP, all users of a trusted proxy look alike.
    // Fall back to normal sign-in in that case, even for a local proxy.
    let strict = app.security.enabled && app.filter.strict_playback();
    let can_delegate = app.security.enabled
        && !strict
        && remote.is_some_and(|ip| Some(ip) != args.trusted_proxy.map(|v| v.to_canonical()));
    // Never use a handoff to rescue a rejected password or an expired session.
    let handoff = if can_delegate
        && identity.is_none()
        && !has_credentials
        && sessions::session_cookie(headers, secure_cookie(app)).is_none()
    {
        handoff::resume(app, &request, client)
    } else {
        None
    };
    if let Some(playback) = &handoff {
        identity = Some(playback.identity.clone());
        trace.reason = Some("player_handoff");
    }
    // Limit only this request, never the cached identity of the account.
    if player_only
        && let Some(id) = &mut identity
        && id.role == Role::Admin
    {
        id.role = Role::User;
    }
    // Guest access never overrides credentials, an existing viewer role, the
    // strict playback setting, or the origin and IP checks above.
    let lan_guest = identity.is_none()
        && !has_credentials
        && player_network
        && !strict
        && args.lan_guests.is_some();
    let panel_viewer = lan_guest
        && app.secure
        && args.lan_guests == Some(LanGuests::Open)
        && own_origin
        && viewing_panel(path);
    let role = if panel_viewer {
        Some(Role::Viewer)
    } else {
        identity.as_ref().map(|id| id.role)
    };
    let guest = app.security.enabled && role.is_none() && !(lan_guest && plain_player);
    trace.account = identity
        .as_ref()
        .map(|id| id.name.chars().take(64).collect());
    let public = login_asset(path)
        || path == "/echo"
        || path == "/robots.txt"
        || (args.public_media && (dlna || (!strict && media(path))))
        || (args.searchwa
            && (matches!(path, "/search" | "/torznab/search")
                || path.starts_with("/search/")
                || path.starts_with("/torznab/search/")));
    let management = matches!(path, "/security" | "/updates" | "/shutdown" | "/power")
        || ((args.httpauth || player_only)
            && path == "/gst/settings"
            && request.method() == Method::POST)
        || (path.starts_with("/ssl/") && path != "/ssl/cert")
        || waf_path(path)
        || matches!(path, "/torznab/test" | "/mcp");
    let admin = ((local && !args.httpauth) || role == Some(Role::Admin)) && !foreign;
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
            let bearer = headers
                .get(header::AUTHORIZATION)
                .and_then(|h| h.to_str().ok())
                .is_some_and(|v| v.to_ascii_lowercase().starts_with("bearer "));
            app.security
                .failure(client, if bearer { Kind::Device } else { Kind::Basic });
            trace.bad_credentials();
        }
        login_required(&request)
    } else if (plain_player || !own_origin)
        && path == "/"
        && matches!(*request.method(), Method::GET | Method::HEAD)
    {
        // Some players probe the root with Basic auth before calling /torrents.
        crate::VERSION.into_response()
    } else if management && !admin {
        trace.reason = Some("admin_required");
        StatusCode::FORBIDDEN.into_response()
    } else if role == Some(Role::Viewer)
        && ((request.method() == Method::POST
            && !matches!(
                path,
                "/settings" | "/torrents" | "/viewed" | "/cache" | "/auth/logout"
            ))
            || path == "/msx/proxy")
    {
        trace.reason = Some("viewer");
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
        let lease = if let Some(id) = &identity {
            match app.security.streams.reserve(id, &request) {
                Ok(lease) => lease,
                Err(error) => {
                    trace.reason = Some("stream_limit");
                    return ([(header::RETRY_AFTER, "5")], error).into_response();
                }
            }
        } else {
            None
        };
        #[cfg(feature = "desktop-updates")]
        let playback = if request.method() == Method::GET
            && (media(path)
                || hls_media(path)
                || path.starts_with("/dav/")
                || path.starts_with("/files/")
                || path.starts_with("/ffp/"))
            && let Some(updates) = &app.updates
        {
            match updates.playback() {
                Ok(lease) => lease,
                Err(error) => return error.into_response(),
            }
        } else {
            None
        };
        if can_delegate
            && has_credentials
            && handoff::picker(path)
            && let Some(id) = &identity
        {
            let source = handoff::Source::new(id, origin.clone());
            request.extensions_mut().insert(source);
        }
        request.extensions_mut().insert(client);
        if let Some(id) = identity {
            request.extensions_mut().insert(id);
        }
        request.extensions_mut().insert(Access {
            guest: guest || unverified_embed,
            admin,
            role,
            player_only,
        });
        let response = if request.method() == Method::POST {
            body::command(next.run(request), slot).await
        } else {
            // A revoked client may still be waiting for the first piece.
            let reading_video = request.method() == Method::GET;
            let response = match lease {
                Some(lease) => lease.serve(next.run(request)).await,
                None => next.run(request).await,
            };
            #[cfg(feature = "desktop-updates")]
            let slot = (slot, playback);
            let handoff = handoff
                .filter(|_| reading_video && response.status().is_success())
                .map(handoff::Playback::reading);
            body::with_permit(response, (slot, handoff))
        };
        if security_path && response.status() == StatusCode::UNAUTHORIZED {
            app.security.failure(client, Kind::Browser);
            trace.bad_credentials();
        }
        response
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
