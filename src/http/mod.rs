mod api;
mod body;
mod cast;
mod dav;
mod dlna;
pub(crate) mod embedded_lan;
mod export;
#[cfg(feature = "external-media")]
mod hls;
mod listeners;
mod mcp;
mod media;
mod msx;
mod openapi;
mod players;
mod playlist;
#[cfg(any(feature = "external-media", target_os = "android"))]
mod probe;
mod range;
mod search;
mod security;
mod stats;
mod subtitles;
mod telegram;
mod tls;
mod tmdb;
#[cfg(feature = "desktop-updates")]
pub mod updates;
mod waf;
mod web;

pub use listeners::Servers;
#[cfg(feature = "router-lite")]
pub use security::init_lite;
pub use waf::reset as reset_waf;

/// Offline hash generation for the installer. No server or database is opened.
pub fn hash_password(password: &[u8]) -> anyhow::Result<String> {
    security::hash_password(password)
}

use std::{
    net::{IpAddr, Ipv4Addr},
    ops::Deref,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU32, Ordering},
    },
};

use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tower_http::{catch_panic::CatchPanicLayer, timeout::RequestBodyTimeoutLayer};

use crate::{
    API_VERSION,
    config::MAX_META,
    library::{Active, CapacityError, Library},
};

#[derive(Clone)]
pub struct App {
    services: Arc<Services>,
    secure: bool,
}

pub struct Services {
    pub library: Arc<Library>,
    pub shutdown: CancellationToken,
    #[cfg(feature = "desktop-updates")]
    pub(crate) updates: Option<Arc<updates::Updater>>,
    addresses: Vec<IpAddr>,
    mobile_address: AtomicU32,
    bound: OnceLock<listeners::Bound>,
    security: security::Security,
    receivers: cast::Receivers,
    tls: OnceLock<tls::Manager>,
    filter: waf::Filter,
    searches: search::Searches,
    poster_lookups: Semaphore,
    msx_requests: Arc<Semaphore>,
    #[cfg(feature = "msx-files")]
    media_share: Option<msx::local::Share>,
    telegram: Option<telegram::Bot>,
    rutor_updates: search::Updates,
    #[cfg(feature = "external-media")]
    hls: Option<hls::Hls>,
    uploads: Arc<Semaphore>,
    exports: Arc<Semaphore>,
    requests: Arc<Semaphore>,
    imports: Semaphore,
}

impl Deref for App {
    type Target = Services;

    fn deref(&self) -> &Services {
        &self.services
    }
}

impl App {
    pub fn new(library: Arc<Library>) -> anyhow::Result<Self> {
        let security = security::Security::new(&library)?;
        msx::remote::validate(&library.args)?;
        let addresses = library.args.bind_addresses();
        let filter = waf::Filter::new(&library.store, &library.args)?;
        // A long HTTP response holds its request permit for the entire read.
        // Keep capacity for control commands when playback is at its limit.
        let request_limit = if crate::ROUTER_LITE {
            8
        } else {
            (usize::from(library.args.max_readers) + 16).max(64)
        };
        #[cfg(not(feature = "external-media"))]
        anyhow::ensure!(
            !library.args.hls && !library.args.gst,
            "external media tools are not in this build"
        );
        #[cfg(feature = "external-media")]
        let hls = if library.args.hls || library.args.gst {
            Some(hls::Hls::new(&library)?)
        } else {
            None
        };
        Ok(Self {
            secure: false,
            services: Arc::new(Services {
                shutdown: CancellationToken::new(),
                #[cfg(feature = "desktop-updates")]
                updates: updates::Updater::new(&library.args),
                addresses,
                mobile_address: AtomicU32::new(0),
                bound: OnceLock::new(),
                #[cfg(feature = "msx-files")]
                media_share: msx::local::Share::new(&library)?,
                rutor_updates: search::Updates::new(&library.args.path),
                telegram: if crate::ROUTER_LITE {
                    None
                } else {
                    telegram::Bot::from_args(&library.args)?
                },
                library,
                security,
                receivers: cast::Receivers::default(),
                tls: OnceLock::new(),
                filter,
                #[cfg(feature = "external-media")]
                hls,
                searches: search::Searches::new(),
                poster_lookups: Semaphore::new(3),
                msx_requests: Arc::new(Semaphore::new(3)),
                imports: Semaphore::new(if crate::ROUTER_LITE { 1 } else { 4 }),
                uploads: Arc::new(Semaphore::new(if crate::ROUTER_LITE { 1 } else { 2 })),
                exports: Arc::new(Semaphore::new(if crate::ROUTER_LITE { 1 } else { 4 })),
                requests: Arc::new(Semaphore::new(request_limit)),
            }),
        })
    }

    fn expire_hls(&self) {
        #[cfg(feature = "external-media")]
        if let Some(hls) = &self.hls {
            hls.expire(&self.library);
        }
    }

    fn has_hls(&self) -> bool {
        self.library.args.gst || self.library.args.hls
    }

    pub async fn maintain(&self) {
        self.filter.maintain();
        self.security.maintain(&self.library).await;
        self.expire_hls();
        self.library.expire().await;
        if let Some(tls) = self.tls.get() {
            tls.refresh(self).await;
        }
    }

    pub(crate) async fn flush_login_history(&self) {
        self.security.flush_history(&self.library).await;
    }

    pub fn tls_router(&self) -> Router {
        Self {
            services: self.services.clone(),
            secure: true,
        }
        .router()
    }

    #[cfg(feature = "external-media")]
    fn media_routes() -> Router<App> {
        Router::new()
            .route("/gst/echo", get(hls::settings::echo))
            .route(
                "/gst/settings",
                get(hls::settings::get).post(hls::settings::update),
            )
            .route("/gst/remove", get(hls::remove))
            .route("/gst/{id}/heartbeat", get(hls::heartbeat))
            .route("/gst/{id}/probe", get(hls::inspect))
            .route("/gst/{id}/master.m3u8", get(hls::playlist::master))
            .route("/gst/{id}/video.m3u8", get(hls::playlist::video))
            .route("/gst/{id}/init.mp4", get(hls::fragment::init))
            .route("/gst/{id}/seg/{name}", get(hls::fragment::segment))
            .route("/gst/{id}/subs/{name}", get(hls::playlist::captions))
            .route("/ffp/status", get(probe::available))
            .route("/ffp/{hash}/{id}", get(probe::probe))
    }

    #[cfg(all(not(feature = "external-media"), target_os = "android"))]
    fn media_routes() -> Router<App> {
        Router::new()
            .route("/ffp/status", get(probe::available))
            .route("/ffp/{hash}/{id}", get(probe::probe))
    }

    #[cfg(not(any(feature = "external-media", target_os = "android")))]
    fn media_routes() -> Router<App> {
        Router::new().route(
            "/ffp/status",
            get(|| async { Json(json!({"available": false})) }),
        )
    }

    fn has_local_media(&self) -> bool {
        #[cfg(feature = "msx-files")]
        if let Some(share) = &self.media_share {
            return share.available();
        }
        false
    }

    fn core_routes() -> Router<App> {
        let upload_limit = if crate::ROUTER_LITE {
            MAX_META
        } else {
            MAX_META * 2
        };
        Router::new()
            .route("/", get(web::index))
            .route("/index.html", get(web::index))
            .route("/login", get(web::login))
            .route("/login.css", get(web::login_css))
            .route("/login.js", get(web::login_js))
            .route("/login/logo.png", get(web::logo))
            .route(
                "/auth/login",
                post(security::sessions::login).layer(DefaultBodyLimit::max(16 * 1024)),
            )
            .route("/auth/logout", post(security::sessions::logout))
            .route("/robots.txt", get(waf::robots))
            .route("/crab.svg", get(web::icon))
            .route("/logo.png", get(web::logo))
            .route("/favicon.png", get(web::favicon))
            .route("/favicon.ico", get(web::favicon))
            .route("/app.css", get(web::css))
            .route("/app.js", get(web::js))
            .route("/echo", get(players::echo))
            .route("/version", get(version))
            .route("/ssl/status", get(tls::status))
            .route("/ssl/cert", get(tls::download))
            .route("/stat", get(api::stat))
            .route("/magnets", get(api::magnets))
            .route("/torrents", post(api::torrents))
            .route(
                "/torrent/upload",
                post(api::upload).layer(DefaultBodyLimit::max(upload_limit + 65536)),
            )
            .route("/cache", post(api::cache))
            .route("/viewed", post(api::viewed))
            .route("/settings", post(api::settings))
            .route("/stream", get(media::stream))
            .route("/stream/", get(media::stream))
            .route("/stream/{*file}", get(media::stream))
            .route("/play/{hash}/{id}", get(media::play))
            .route("/playlist", get(playlist::single))
            .route("/playlist/", get(playlist::single))
            .route("/playlist/{*file}", get(playlist::single))
            .route("/playlistall/all.m3u", get(playlist::all))
    }

    fn full_routes() -> Router<App> {
        let routes = Self::media_routes();
        #[cfg(feature = "desktop-updates")]
        let routes = routes.route("/updates", get(updates::status).post(updates::command));
        #[cfg(feature = "msx-files")]
        let routes = routes.merge(msx::local::routes());
        routes
            .merge(Self::core_routes())
            .merge(openapi::routes())
            .route("/security.css", get(web::security_css))
            .route("/security.js", get(web::security_js))
            .route(
                "/security",
                get(security::control::status)
                    .post(security::control::modify)
                    .layer(DefaultBodyLimit::max(16 * 1024)),
            )
            .route("/docs", get(web::guide))
            .route("/docs/", get(web::guide))
            .route("/dav", any(dav::handle))
            .route("/dav/", any(dav::handle))
            .route("/dav/{*path}", any(dav::handle))
            .route("/dlna/device.xml", get(dlna::device))
            .route("/dlna/{name}/scpd.xml", get(dlna::schema))
            .route(
                "/dlna/{name}/control",
                post(dlna::control).layer(DefaultBodyLimit::max(32 * 1024)),
            )
            .route("/msx/", get(msx::catalog))
            .route("/msx/imdb/{id}", get(msx::remote::imdb))
            .route(
                "/msx/proxy",
                get(msx::remote::proxy).post(msx::remote::proxy),
            )
            .route("/msx/start.json", get(msx::start).post(msx::set_start))
            .route("/msx/library.json", get(msx::catalog))
            .route("/msx/files/{hash}", get(msx::files))
            .route("/msx/trn", get(msx::saved).post(msx::status))
            .route("/updates.js", get(web::updates_js))
            .route("/i18n.js", get(web::i18n))
            .route("/stats.css", get(web::stats_css))
            .route("/stats.js", get(web::stats_js))
            .route("/player.js", get(web::player_js))
            .route("/cast.html", get(web::cast_page))
            .route("/cast.js", get(web::cast_js))
            .route("/cast/open", post(cast::open))
            .route("/cast/close/{id}", post(cast::close))
            .route("/hls.min.js", get(web::hls_js))
            .route("/hls.LICENSE", get(web::hls_license))
            .route("/settings.css", get(web::settings_css))
            .route("/settings.js", get(web::settings_js))
            .route("/waf.js", get(web::waf_js))
            .route("/waf.css", get(web::waf_css))
            .route(
                "/ssl/upload",
                post(tls::change).layer(DefaultBodyLimit::max(tls::MAX_UPLOAD)),
            )
            .route("/ssl/selfsigned", post(tls::change))
            .route("/ssl/regenerate", post(tls::change))
            .route("/ssl/paths", post(tls::change))
            .route("/waf", get(waf::get).post(waf::update))
            .route("/waf/activity", get(waf::activity))
            .route("/waf/control", post(waf::control))
            .route("/mcp", post(mcp::handle))
            .route("/tmdb/settings", get(api::tmdb))
            .route("/tmdb/posters", post(tmdb::posters))
            .route("/tmdb.svg", get(web::tmdb_logo))
            .route("/posters.js", get(web::posters_js))
            .route("/posters.css", get(web::posters_css))
            .route("/rutor/update", post(search::request_update))
            .route("/search", get(search::rutor))
            .route("/search/", get(search::rutor))
            .route("/search/{*query}", get(search::rutor))
            .route("/torznab/search", get(search::torznab))
            .route("/torznab/search/", get(search::torznab))
            .route("/torznab/search/{*query}", get(search::torznab))
            .route("/torznab/test", post(search::test))
            .route(
                "/storage/settings",
                get(api::storage).post(api::update_storage),
            )
            .route("/mediabase", get(api::media_base))
            .route("/subs/{hash}/{id}", get(subtitles::subtitles))
            .route("/download/{size}", get(media::download))
            .route("/power", post(api::power))
            .route("/shutdown", post(api::shutdown))
    }

    pub fn router(&self) -> Router {
        let routes = if crate::ROUTER_LITE {
            Self::core_routes().layer(DefaultBodyLimit::max(32 * 1024))
        } else {
            Self::full_routes().layer(DefaultBodyLimit::max(256 * 1024))
        };
        routes
            .layer(RequestBodyTimeoutLayer::new(
                std::time::Duration::from_secs(30),
            ))
            .layer(middleware::from_fn_with_state(
                self.clone(),
                security::guard,
            ))
            .layer(CatchPanicLayer::new())
            .with_state(self.clone())
    }

    fn mobile_address(&self) -> Option<Ipv4Addr> {
        let address = self.mobile_address.load(Ordering::Acquire);
        (address != 0).then(|| Ipv4Addr::from_bits(address))
    }

    // An embedded app can choose to expose only the native API or a single
    // WebView. Starting a standalone server does not require a LAN flag.
    fn web_players_enabled(&self) -> bool {
        let args = &self.library.args;
        args.embedded.is_none() || args.player_access() || self.mobile_address().is_some()
    }

    fn lan_guest_players(&self) -> bool {
        self.library.args.lan_guests.is_some() && !self.filter.strict_playback()
    }

    pub(crate) fn listening_addresses(&self) -> &[IpAddr] {
        self.bound
            .get()
            .map_or(&self.addresses, |bound| &bound.addresses)
    }

    fn http_port(&self) -> u16 {
        self.bound
            .get()
            .map_or(self.library.args.port, |bound| bound.http_port)
    }

    fn origin(&self, headers: &HeaderMap) -> String {
        let args = &self.library.args;
        let (scheme, port) = if self.secure {
            ("https", args.sslport)
        } else {
            ("http", self.http_port())
        };
        match security::authority(headers) {
            Some(host) => format!("{scheme}://{host}"),
            None => format!("{scheme}://127.0.0.1:{port}"),
        }
    }

    fn media_base(&self, headers: &HeaderMap) -> String {
        let args = &self.library.args;
        if let Some(url) = &args.public_url {
            let base = url.as_str().trim_end_matches('/');
            if !self.secure && !args.http_players.is_empty() {
                // Keep the public port even when Docker maps it to another one.
                return base.replacen("https://", "http://", 1);
            }
            return base.to_owned();
        }
        if self.secure
            && args.http_media
            && let Some(host) = security::authority(headers)
        {
            return format!("http://{}:{}", host.host(), self.http_port());
        }
        self.origin(headers)
    }

    async fn acquire(&self, hash: &str) -> Result<Arc<Active>> {
        self.library.acquire(hash).await.map_err(|error| {
            if error.is::<CapacityError>() {
                ApiError::busy(error)
            } else {
                ApiError::missing()
            }
        })
    }

    fn writable(&self) -> Result<()> {
        if self.library.args.rdb {
            return Err(ApiError(StatusCode::FORBIDDEN, "read-only database".into()));
        }
        Ok(())
    }

    pub(super) fn ensure_enabled(&self) -> Result<()> {
        if !self.library.is_enabled() {
            return Err(ApiError::busy("server is disabled"));
        }
        Ok(())
    }
}

async fn version(
    State(app): State<App>,
    Extension(access): Extension<security::Access>,
    identity: Option<Extension<security::sessions::Identity>>,
) -> Json<Value> {
    let args = &app.library.args;
    let settings = app.library.settings();
    let mobile = app.mobile_address();
    let lan = args.lan || mobile.is_some();
    let (all_players, custom_player) = if app.web_players_enabled() {
        app.filter.player_policy()
    } else {
        (false, !args.player_origins.is_empty())
    };
    #[cfg(feature = "desktop-updates")]
    let updates = access.admin && app.updates.is_some();
    #[cfg(not(feature = "desktop-updates"))]
    let updates = false;
    let mut addresses = app.listening_addresses().to_vec();
    addresses.extend(mobile.map(IpAddr::V4));
    let mut info = json!({
        "name": "CrabServer",
        "version": env!("CARGO_PKG_VERSION"),
        "api": API_VERSION,
        "engine": "streamforge-librqbit",
        "enabled": app.library.is_enabled(),
        "friendly_name": settings.friendly_name,
        "read_only": args.rdb,
        "admin": access.admin,
        "auth": args.httpauth,
        "role": access.role,
        "account": identity.as_ref().map(|id| &id.name),
        "session": identity.as_ref().map(|id| id.kind),
        "cast": access.admin && !args.httpauth && args.embedded.is_none(),
        "embedded": args.embedded.is_some(),
        "lan": lan,
        "prisma": args.player_access(),
        "compat_echo": args.compat_echo,
        "msx": args.msx && !crate::ROUTER_LITE,
        "local_media": app.has_local_media(),
        "addresses": addresses,
        "http_port": app.http_port(),
        "ssl": args.ssl,
        "offline": args.offline,
        "hls": app.has_hls(),
        "gst": args.gst,
        "webdav": args.webdav && !crate::ROUTER_LITE,
        "fuse": app.library.mounted.load(std::sync::atomic::Ordering::Acquire),
        "dlna": settings.enable_dlna,
        "bonjour": settings.enable_bonjour,
        "telegram": access.admin && app.telegram.is_some(),
        "torznab": settings.enable_torznab_search,
        "rutor": settings.enable_rutor_search,
        "rutor_index": (access.admin && !crate::ROUTER_LITE).then(|| app.rutor_updates.status()),
        "use_disk": settings.use_disk,
        "cache_bytes": app.library.cache_bytes(),
        "reserved_bytes": app.library.engine.reserved_bytes(),
        "memory_mib": args.memory_mib,
        "active_readers": app.library.engine.active_readers(),
        "max_readers": args.max_readers,
        "fixed_peer_port": args.torrentaddr.map(|addr| addr.port()),
        "tcp_only": crate::ROUTER_LITE || args.offline || args.proxyurl.is_some(),
    });
    if app.lan_guest_players() {
        info["lan_guest_players"] = Value::Bool(true);
    }
    if crate::ROUTER_LITE {
        info["lite"] = Value::Bool(true);
        info["connections_limit"] = json!(settings.connections_limit);
        info["upload"] = Value::Bool(!settings.disable_upload);
    }
    info["web_players"] = if all_players { json!(["*"]) } else { json!([]) };
    info["custom_web_player"] = Value::Bool(custom_player);
    info["allow_all_players"] = Value::Bool(all_players);
    info["updates"] = Value::Bool(updates);
    Json(info)
}

pub type Result<T> = std::result::Result<T, ApiError>;

#[derive(Debug)]
pub struct ApiError(pub StatusCode, pub String);

impl ApiError {
    fn add_torrent(error: anyhow::Error) -> Self {
        if error.is::<CapacityError>() {
            Self::busy(error)
        } else {
            Self::bad(error)
        }
    }

    fn bad(message: impl ToString) -> Self {
        Self(StatusCode::BAD_REQUEST, message.to_string())
    }

    fn missing() -> Self {
        Self(StatusCode::NOT_FOUND, "torrent or file not found".into())
    }

    fn busy(message: impl ToString) -> Self {
        Self(StatusCode::SERVICE_UNAVAILABLE, message.to_string())
    }

    fn timeout(message: impl ToString) -> Self {
        Self(StatusCode::GATEWAY_TIMEOUT, message.to_string())
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        tracing::error!(%error, "request failed");
        Self(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal server error".into(),
        )
    }
}

#[derive(Clone, Copy)]
struct CapacityReason(&'static str);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = (self.0, Json(json!({"error": self.1}))).into_response();
        if self.0 == StatusCode::SERVICE_UNAVAILABLE {
            // Only fixed codes may enter the journal. Keep the existing API
            // response and never copy arbitrary engine errors into activity.
            let reason = match self.1.as_str() {
                crate::engine::CACHE_EXHAUSTED => "cache_budget",
                crate::engine::READER_LIMIT => "reader_limit",
                crate::engine::TORRENT_READER_LIMIT => "torrent_reader_limit",
                crate::library::ACTIVE_LIMIT => "active_torrent_limit",
                crate::library::METADATA_LIMIT => "metadata_budget",
                _ => return response,
            };
            response.extensions_mut().insert(CapacityReason(reason));
        }
        response
    }
}

fn decode<T: DeserializeOwned>(body: &[u8]) -> Result<T> {
    // Older clients send JSON as text/plain or without a content type.
    serde_json::from_slice(body).map_err(ApiError::bad)
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
