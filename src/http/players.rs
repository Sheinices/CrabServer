//! Interoperability with web players using the TorrServer HTTP API.

use axum::{
    extract::State,
    http::{HeaderMap, header},
    response::IntoResponse,
};

use super::{App, Result};
use crate::VERSION;

const VOKINO: &[&str] = &["web.vokino.pro", "web.vokino.co", "web.vokino.tv"];

fn host(value: &str) -> Option<&str> {
    value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"))
}

fn needs_marker(headers: &HeaderMap) -> bool {
    // This is a response format hint only. The guard has already applied
    // authentication, Origin and the WAF independently.
    let origin = headers
        .get(header::ORIGIN)
        .or_else(|| headers.get(header::REFERER));
    origin
        .and_then(|v| v.to_str().ok())
        .and_then(host)
        .and_then(|value| value.split('/').next())
        .is_some_and(|name| VOKINO.contains(&name))
}

pub(super) async fn echo(State(app): State<App>, headers: HeaderMap) -> Result<impl IntoResponse> {
    app.ensure_enabled()?;
    // VoKino selects the /torrents API by the first three characters.
    // 1.2 is a protocol marker, never the application's own version.
    let text = if app.library.args.compat_echo || needs_marker(&headers) {
        format!("1.2 {VERSION}")
    } else {
        VERSION.to_owned()
    };
    Ok((
        [
            ("x-crabserver-version", VERSION),
            ("cache-control", "no-store"),
            ("vary", "Origin, Referer"),
        ],
        text,
    ))
}
