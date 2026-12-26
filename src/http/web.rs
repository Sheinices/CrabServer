use axum::{
    http::{HeaderValue, header},
    response::{IntoResponse, Response},
};

pub(super) fn asset(media: &'static str, body: &'static [u8]) -> Response {
    let mut response = ([(header::CONTENT_TYPE, media)], body).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'self'; media-src 'self' blob: data:; img-src 'self' https: http:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'"),
    );
    response
}

pub async fn index() -> Response {
    asset(
        "text/html; charset=utf-8",
        if crate::ROUTER_LITE {
            include_bytes!("../../web/lite/index.html")
        } else {
            include_bytes!("../../web/index.html")
        },
    )
}

pub async fn login() -> Response {
    asset(
        "text/html; charset=utf-8",
        include_bytes!("../../web/login.html"),
    )
}

pub async fn login_css() -> Response {
    asset(
        "text/css; charset=utf-8",
        include_bytes!("../../web/login.css"),
    )
}

pub async fn login_js() -> Response {
    asset(
        "text/javascript; charset=utf-8",
        include_bytes!("../../web/login.js"),
    )
}

pub async fn security_css() -> Response {
    asset(
        "text/css; charset=utf-8",
        include_bytes!("../../web/security.css"),
    )
}

pub async fn security_js() -> Response {
    asset(
        "text/javascript; charset=utf-8",
        include_bytes!("../../web/security.js"),
    )
}

pub async fn guide() -> Response {
    let mut response = asset(
        "text/html; charset=utf-8",
        include_bytes!("../../web/guide.html"),
    );
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(include_str!("../../web/guide.csp").trim_ascii_end()),
    );
    response
}

pub async fn css() -> Response {
    asset(
        "text/css; charset=utf-8",
        if crate::ROUTER_LITE {
            include_bytes!("../../web/lite/app.css")
        } else {
            include_bytes!("../../web/app.css")
        },
    )
}

pub async fn i18n() -> Response {
    asset(
        "text/javascript; charset=utf-8",
        include_bytes!("../../web/i18n.js"),
    )
}

pub async fn js() -> Response {
    asset(
        "text/javascript; charset=utf-8",
        if crate::ROUTER_LITE {
            include_bytes!("../../web/lite/app.js")
        } else {
            include_bytes!("../../web/app.js")
        },
    )
}

pub async fn updates_js() -> Response {
    asset(
        "text/javascript; charset=utf-8",
        include_bytes!("../../web/updates.js"),
    )
}

pub async fn tmdb_logo() -> Response {
    asset("image/svg+xml", include_bytes!("../../web/tmdb.svg"))
}

pub async fn posters_js() -> Response {
    asset(
        "text/javascript; charset=utf-8",
        include_bytes!("../../web/posters.js"),
    )
}

pub async fn posters_css() -> Response {
    asset(
        "text/css; charset=utf-8",
        include_bytes!("../../web/posters.css"),
    )
}

pub async fn stats_css() -> Response {
    asset(
        "text/css; charset=utf-8",
        include_bytes!("../../web/stats.css"),
    )
}

pub async fn stats_js() -> Response {
    asset(
        "text/javascript; charset=utf-8",
        include_bytes!("../../web/stats.js"),
    )
}

pub async fn cast_page() -> Response {
    let mut response = asset(
        "text/html; charset=utf-8",
        include_bytes!("../../web/cast.html"),
    );
    // Only the optional sender window can load the Google Web Sender SDK.
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'self'; script-src 'self' https://www.gstatic.com; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'"),
    );
    response
}

pub async fn cast_js() -> Response {
    asset(
        "text/javascript; charset=utf-8",
        include_bytes!("../../web/cast.js"),
    )
}

pub async fn player_js() -> Response {
    asset(
        "text/javascript; charset=utf-8",
        include_bytes!("../../web/player.js"),
    )
}

pub async fn hls_js() -> Response {
    asset(
        "text/javascript; charset=utf-8",
        include_bytes!("../../vendor/hls.js/hls.min.js"),
    )
}

pub async fn hls_license() -> Response {
    asset(
        "text/plain; charset=utf-8",
        include_bytes!("../../vendor/hls.js/LICENSE"),
    )
}

pub async fn waf_css() -> Response {
    asset(
        "text/css; charset=utf-8",
        include_bytes!("../../web/waf.css"),
    )
}

pub async fn waf_js() -> Response {
    asset(
        "text/javascript; charset=utf-8",
        include_bytes!("../../web/waf.js"),
    )
}

pub async fn settings_css() -> Response {
    asset(
        "text/css; charset=utf-8",
        include_bytes!("../../web/settings.css"),
    )
}

pub async fn settings_js() -> Response {
    asset(
        "text/javascript; charset=utf-8",
        include_bytes!("../../web/settings.js"),
    )
}

pub async fn icon() -> Response {
    asset("image/svg+xml", include_bytes!("../../web/crab.svg"))
}

pub async fn logo() -> Response {
    asset("image/png", include_bytes!("../../web/logo.png"))
}

pub async fn favicon() -> Response {
    asset("image/png", include_bytes!("../../web/favicon.png"))
}
