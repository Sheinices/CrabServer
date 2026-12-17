//! Same-origin, read-only Swagger UI. Never send the schema to a third party.

mod body;
mod routes;
mod schema;

use std::io::Read;

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, HeaderValue, header},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use flate2::read::GzDecoder;

use super::{App, web::asset};

const BUNDLE: &[u8] = include_bytes!("../../../vendor/swagger-ui/swagger-ui-bundle.js.gz");
const STYLES: &[u8] = include_bytes!("../../../vendor/swagger-ui/swagger-ui.css.gz");

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/openapi.json", get(document))
        .route(
            "/swagger",
            get(|| async { Redirect::temporary("/swagger/") }),
        )
        .route("/swagger/", get(index))
        .route("/swagger/index.html", get(index))
        .route("/swagger/doc.json", get(document))
        .route("/swagger/swagger-ui-bundle.js", get(bundle))
        .route("/swagger/swagger-ui.css", get(styles))
        .route("/swagger/init.js", get(init))
        .route("/swagger/crab.css", get(css))
}

async fn document(State(app): State<App>) -> impl IntoResponse {
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(schema::document(&app)),
    )
}

async fn index() -> Response {
    let mut res = asset(
        "text/html; charset=utf-8",
        include_bytes!("../../../web/swagger.html"),
    );
    res.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'",
        ),
    );
    res
}

async fn init() -> Response {
    asset(
        "text/javascript; charset=utf-8",
        include_bytes!("../../../web/swagger.js"),
    )
}

async fn css() -> Response {
    asset(
        "text/css; charset=utf-8",
        include_bytes!("../../../web/swagger.css"),
    )
}

async fn bundle(headers: HeaderMap) -> Response {
    compressed(&headers, "text/javascript; charset=utf-8", BUNDLE)
}

async fn styles(headers: HeaderMap) -> Response {
    compressed(&headers, "text/css; charset=utf-8", STYLES)
}

fn compressed(headers: &HeaderMap, content_type: &'static str, data: &'static [u8]) -> Response {
    let gzip = headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|token| token.trim().eq_ignore_ascii_case("gzip"));
    let mut result = if gzip {
        let mut res = asset(content_type, data);
        res.headers_mut()
            .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        res
    } else {
        let mut bytes = Vec::new();
        if GzDecoder::new(data).read_to_end(&mut bytes).is_err() {
            return axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        ([(header::CONTENT_TYPE, content_type)], bytes).into_response()
    };
    result
        .headers_mut()
        .insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    result
}
