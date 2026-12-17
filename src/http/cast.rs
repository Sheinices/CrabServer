//! A Cast receiver fetches media from a different origin. Only grant CORS
//! for the selected file and that receiver's HLS session, never the API.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use axum::{
    Extension, Json,
    extract::{Path, State},
    http::{HeaderMap, Method, StatusCode, Uri},
};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ApiError, App, Result, security::Access};
use crate::links::hash_id;

const IDLE: Duration = Duration::from_secs(30 * 60);
const MAX_RECEIVERS: usize = 16;

#[derive(Default)]
pub(super) struct Receivers(Mutex<HashMap<String, Grant>>);

struct Grant {
    url: String,
    media_prefix: Option<String>,
    last_used: Instant,
}

impl Grant {
    fn accepts(&self, uri: &Uri) -> bool {
        if uri.path_and_query().is_some_and(|p| p.as_str() == self.url) {
            return true;
        }
        let Some(suffix) = self
            .media_prefix
            .as_deref()
            .and_then(|p| uri.path().strip_prefix(p))
        else {
            return false;
        };
        matches!(suffix, "video.m3u8" | "init.mp4")
            || suffix.starts_with("seg/")
            || suffix.starts_with("subs/")
    }
}

impl Receivers {
    pub(super) fn permits(&self, method: &Method, uri: &Uri) -> bool {
        if !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
            return false;
        }
        let mut grants = self.0.lock();
        grants.retain(|_, entry| entry.last_used.elapsed() < IDLE);
        let Some(grant) = grants.values_mut().find(|g| g.accepts(uri)) else {
            return false;
        };
        grant.last_used = Instant::now();
        true
    }
}

#[derive(Deserialize)]
pub(super) struct Open {
    hash: String,
    index: usize,
    audio: usize,
    hls: bool,
}

pub(super) async fn open(
    State(app): State<App>,
    Extension(access): Extension<Access>,
    headers: HeaderMap,
    Json(input): Json<Open>,
) -> Result<Json<Value>> {
    access.require_admin()?;
    app.ensure_enabled()?;
    if app.library.args.embedded.is_some() {
        return Err(ApiError::missing());
    }
    // The default receiver cannot authenticate against the user's server.
    // In particular, do not place Basic credentials into a receiver URL.
    if app.library.args.httpauth {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            "Cast requires a server without HTTP authentication".into(),
        ));
    }
    let hash = hash_id(&input.hash).map_err(ApiError::bad)?;
    if input.index == 0 || !app.library.contains(&hash) {
        return Err(ApiError::missing());
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    let (url, media_prefix) = if input.hls {
        if !app.has_hls() {
            return Err(ApiError::missing());
        }
        let sid = format!("cast-{id}");
        let query = format!("index={}&audio={}&sid={sid}", input.index, input.audio);
        (
            format!("/gst/{hash}/master.m3u8?{query}"),
            Some(format!("/gst/{hash}.{sid}/")),
        )
    } else {
        (format!("/play/{hash}/{}?cast={id}", input.index), None)
    };
    let mut receivers = app.receivers.0.lock();
    receivers.retain(|_, entry| entry.last_used.elapsed() < IDLE);
    if receivers.len() >= MAX_RECEIVERS {
        return Err(ApiError::busy("too many Cast sessions"));
    }
    let result = json!({"base": app.media_base(&headers), "path": url, "id": id});
    receivers.insert(
        id,
        Grant {
            url,
            media_prefix,
            last_used: Instant::now(),
        },
    );
    Ok(Json(result))
}

pub(super) async fn close(
    State(app): State<App>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> Result<StatusCode> {
    access.require_admin()?;
    let _grant = app.receivers.0.lock().remove(&id);
    #[cfg(feature = "external-media")]
    if let Some(prefix) = _grant.and_then(|g| g.media_prefix) {
        // The TV may have disconnected before fetching its master playlist.
        let session = prefix.trim_start_matches("/gst/").trim_end_matches('/');
        let _ = super::hls::close_session(&app, session).await;
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_selected_media_gets_temporary_cors() {
        let grants = Receivers::default();
        grants.0.lock().insert(
            "test".into(),
            Grant {
                url: "/gst/hash/master.m3u8?index=2&audio=1&sid=cast-test".into(),
                media_prefix: Some("/gst/hash.cast-test/".into()),
                last_used: Instant::now(),
            },
        );
        for path in [
            "/gst/hash/master.m3u8?index=2&audio=1&sid=cast-test",
            "/gst/hash.cast-test/video.m3u8?audio=1",
            "/gst/hash.cast-test/seg/1.m4s",
            "/gst/hash.cast-test/subs/1.m3u8",
        ] {
            let uri: Uri = path.parse().unwrap();
            assert!(grants.permits(&Method::OPTIONS, &uri));
            assert!(grants.permits(&Method::GET, &uri));
            assert!(!grants.permits(&Method::POST, &uri));
        }
        for path in [
            "/gst/hash/master.m3u8?index=1&audio=1&sid=cast-test",
            "/gst/hash.cast-test/heartbeat",
            "/gst/hash.other/seg/1.m4s",
            "/gst/remove?hash=hash.cast-test",
            "/settings",
        ] {
            assert!(!grants.permits(&Method::GET, &path.parse().unwrap()));
        }
        grants.0.lock().get_mut("test").unwrap().last_used -= IDLE;
        assert!(!grants.permits(
            &Method::GET,
            &"/gst/hash.cast-test/init.mp4".parse().unwrap()
        ));
    }
}
