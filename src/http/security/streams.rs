//! One playback slot per authenticated client and title. Range retries and
//! parallel HLS segments share it. Idle HLS sessions have a short grace period.
use std::{
    collections::HashMap,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use axum::{
    body::{Body, Bytes, HttpBody},
    extract::Request,
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
};
use http_body::{Frame, SizeHint};
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use super::sessions::Identity;
use crate::http::{ApiError, Result};

const HLS_IDLE: Duration = Duration::from_secs(30);

#[derive(Hash, Eq, PartialEq, Clone)]
struct Slot {
    session: String,
    media: [u8; 32],
}

impl Slot {
    fn new(identity: &Identity, media: &str) -> Self {
        let mut digest = [0; 32];
        digest.copy_from_slice(
            ring::digest::digest(&ring::digest::SHA256, media.as_bytes()).as_ref(),
        );
        Self {
            session: identity.id.clone(),
            media: digest,
        }
    }
}

struct View {
    name: String,
    active: usize,
    last_segment: Option<Instant>,
    closing: bool,
    revoked: CancellationToken,
}

impl View {
    fn active(&self) -> bool {
        !self.revoked.is_cancelled()
            && (self.active > 0 || self.last_segment.is_some_and(|t| t.elapsed() < HLS_IDLE))
    }
}

#[derive(Default, Clone)]
pub(super) struct Streams(Arc<Mutex<HashMap<Slot, View>>>);

pub(super) struct Lease {
    slots: Streams,
    key: Slot,
    hls: bool,
    completed: bool,
    revoked: CancellationToken,
}

fn playback(request: &Request) -> Option<(String, bool)> {
    if request.method() != Method::GET {
        return None;
    }
    let path = request.uri().path();
    let query =
        || url::form_urlencoded::parse(request.uri().query().unwrap_or_default().as_bytes());
    if let Some((id, item)) = path.strip_prefix("/gst/").and_then(|s| s.split_once('/')) {
        if matches!(item, "probe" | "heartbeat") || item.starts_with("subs/") {
            return None;
        }
        let mut key = percent_encoding::percent_decode_str(id)
            .decode_utf8_lossy()
            .into_owned();
        if item == "master.m3u8" {
            if let Ok(hash) = crate::links::hash_id(&key) {
                key = hash;
            }
            if let Some((_, sid)) = query().find(|(k, _)| k == "sid")
                && !sid.is_empty()
            {
                key.push('.');
                key.push_str(&sid);
            }
        }
        return Some((format!("gst/{key}"), true));
    }
    if path == "/stream" || path.starts_with("/stream/") {
        let params: HashMap<_, _> = query().collect();
        if params.contains_key("play")
            && !params.contains_key("stat")
            && !params.contains_key("m3u")
        {
            let hash = params.get("link")?;
            let index = params.get("index").map(|v| v.as_ref()).unwrap_or("");
            // Separate viewers share a backend session. Parallel ranges using
            // the same ticket still count as a single stream.
            if let Some(ticket) = params.get("ticket") {
                return Some((format!("/play/{hash}/{index}?ticket={ticket}"), false));
            }
            return Some((format!("/play/{hash}/{index}"), false));
        }
    }
    if ["/play/", "/dav/", "/files/"]
        .iter()
        .any(|prefix| path.starts_with(prefix))
    {
        return Some((path.into(), false));
    }
    None
}

impl Streams {
    pub fn expire(&self) {
        self.0.lock().retain(|_, v| v.active());
    }

    pub fn count(&self, name: &str) -> usize {
        self.0
            .lock()
            .values()
            .filter(|v| v.name == name && v.active())
            .count()
    }

    pub fn in_use(&self, session: &str) -> bool {
        self.0
            .lock()
            .iter()
            .any(|(slot, view)| slot.session == session && view.active())
    }

    pub fn reserve(&self, identity: &Identity, request: &Request) -> Result<Option<Lease>> {
        let Some((media, hls)) = playback(request) else {
            return Ok(None);
        };
        let key = Slot::new(identity, &media);
        let mut slots = self.0.lock();
        slots.retain(|_, v| v.active());
        if identity.revoked.is_cancelled() {
            return Err(super::sessions::unauthorized());
        }
        if !slots.contains_key(&key) {
            let limit = identity.max_streams as usize;
            if limit != 0 && slots.values().filter(|v| v.name == identity.name).count() >= limit {
                return Err(ApiError(
                    StatusCode::TOO_MANY_REQUESTS,
                    "playback limit reached".into(),
                ));
            }
            if slots.len() >= 4096 {
                return Err(ApiError::busy("playback slots full"));
            }
        }
        let view = slots.entry(key.clone()).or_insert_with(|| View {
            name: identity.name.clone(),
            active: 0,
            last_segment: None,
            closing: false,
            revoked: identity.revoked.clone(),
        });
        view.closing = false;
        view.active += 1;
        Ok(Some(Lease {
            slots: self.clone(),
            key,
            hls,
            completed: false,
            revoked: identity.revoked.clone(),
        }))
    }

    #[cfg(feature = "external-media")]
    pub fn finish_hls(&self, identity: &Identity, id: &str) -> bool {
        let key = Slot::new(identity, &format!("gst/{id}"));
        let mut slots = self.0.lock();
        let Some(view) = slots.get_mut(&key) else {
            return false;
        };
        view.closing = true;
        view.last_segment = None;
        if view.active == 0 {
            slots.remove(&key);
        }
        true
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut slots = self.slots.0.lock();
        if let Some(v) = slots.get_mut(&self.key) {
            v.active = v.active.saturating_sub(1);
            if self.completed && self.hls && !v.closing {
                v.last_segment = Some(Instant::now());
            }
            if !v.active() {
                slots.remove(&self.key);
            }
        }
    }
}

impl Lease {
    pub async fn serve(mut self, handler: impl Future<Output = Response>) -> Response {
        let response = tokio::select! {
            biased;
            _ = self.revoked.cancelled() => return StatusCode::UNAUTHORIZED.into_response(),
            response = handler => response,
        };
        if !response.status().is_success() {
            return response;
        }
        self.completed = true;
        response.map(|body| {
            Body::new(Playing {
                body,
                cancelled: Box::pin(self.revoked.clone().cancelled_owned()),
                _lease: self,
            })
        })
    }
}

struct Playing {
    body: Body,
    cancelled: Pin<Box<dyn Future<Output = ()> + Send>>,
    _lease: Lease,
}

impl HttpBody for Playing {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<std::result::Result<Frame<Bytes>, Self::Error>>> {
        if self.cancelled.as_mut().poll(cx).is_ready() {
            return Poll::Ready(None);
        }
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}
