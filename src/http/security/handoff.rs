//! A TV app authenticates the file picker, then opens a different player.
//! Keep the short-lived permission inside the originating login session.

use std::{
    collections::VecDeque,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use axum::{
    extract::Request,
    http::{HeaderValue, Method, Uri, header},
};
use parking_lot::Mutex;
use ring::digest;
use serde::Deserialize;

use super::{
    Role,
    sessions::{Client, Identity, Kind, now},
};
use crate::{http::App, library::Active, links::hash_id};

const IDLE: Duration = Duration::from_secs(120);
const MAX_GRANTS: usize = 4;
const MAX_READERS: usize = 4;
type ReaderId = [u8; 32];

pub(super) fn picker(path: &str) -> bool {
    matches!(path, "/torrents" | "/stream")
        || path.starts_with("/stream/")
        || (path.starts_with("/gst/")
            && (path.ends_with("/probe") || path.ends_with("/master.m3u8")))
}

#[derive(Clone)]
pub(in crate::http) struct Source {
    session: String,
    origin: Option<HeaderValue>,
}

impl Source {
    pub(super) fn new(identity: &Identity, origin: Option<HeaderValue>) -> Self {
        Self {
            session: identity.id.clone(),
            origin,
        }
    }

    pub(in crate::http) fn select(&self, app: &App, hash: &str, index: Option<usize>) {
        // An authorized preload or probe can outlive a change of WAF policy.
        if app.filter.strict_playback() {
            return;
        }
        let Some(active) = app.library.active(hash) else {
            return;
        };
        let mut state = app.security.state.lock();
        let Some(visit) = state
            .live
            .values_mut()
            .find(|v| v.identity.id == self.session)
        else {
            return;
        };
        if visit.identity.kind == Kind::Browser || visit.identity.revoked.is_cancelled() {
            return;
        }
        let origin = self.origin.as_ref().map(HeaderValue::as_bytes);
        visit.handoffs.select(&active, app.secure, origin, index);
    }
}

#[derive(Default)]
pub(super) struct Grants(VecDeque<Grant>);

impl Grants {
    fn select(
        &mut self,
        active: &Arc<Active>,
        secure: bool,
        origin: Option<&[u8]>,
        index: Option<usize>,
    ) {
        self.0
            .retain(|grant| grant.active.strong_count() > 0 && grant.valid());
        let same_source =
            |grant: &Grant| grant.matches(active, secure) && grant.origin.as_deref() == origin;
        // The same get command opens the file picker and polls preload progress.
        // A poll must not widen the selected index or detach a long Range read.
        if index.is_none()
            && let Some(current) = self.0.iter_mut().find(|grant| same_source(grant))
            && (current.picked_file || current.reading())
        {
            if current.readers.is_empty() {
                current.selected = Instant::now();
                *current.touched.lock() = current.selected;
            }
            return;
        }
        // Apps can warm the next episode while still reading the current one.
        // Retain only previously started, file-specific streams in that case.
        self.0.retain(|grant| {
            !grant.matches(active, secure)
                || (same_source(grant)
                    && index.is_some()
                    && grant.index != index
                    && !grant.readers.is_empty())
        });
        let selected = Instant::now();
        self.0.push_front(Grant {
            active: Arc::downgrade(active),
            secure,
            // Do not keep the original HTTP receive buffer alive with the grant.
            origin: origin.map(<[u8]>::to_vec),
            index,
            picked_file: index.is_some(),
            selected,
            readers: Vec::new(),
            touched: Arc::new(Mutex::new(selected)),
        });
        self.0.truncate(MAX_GRANTS);
    }
}

struct Grant {
    active: Weak<Active>,
    secure: bool,
    origin: Option<Vec<u8>>,
    index: Option<usize>,
    picked_file: bool,
    selected: Instant,
    readers: Vec<ReaderId>,
    touched: Arc<Mutex<Instant>>,
}

impl Grant {
    fn matches(&self, active: &Arc<Active>, secure: bool) -> bool {
        self.secure == secure && self.active.as_ptr() == Arc::as_ptr(active)
    }

    fn reading(&self) -> bool {
        Arc::strong_count(&self.touched) > 1
    }

    fn valid(&self) -> bool {
        // A long Range response is still playing. Count idle time from the
        // end of the response so seeking after a long scene still works.
        self.reading() || self.touched.lock().elapsed() < IDLE
    }

    fn accepts(&self, reader: &ReaderId) -> bool {
        // A probe, a demuxer and a decoder can present different User-Agents.
        // Only the authenticated selection opens a window for new readers.
        self.readers.contains(reader)
            || (self.selected.elapsed() < IDLE && self.readers.len() < MAX_READERS)
    }
}

pub(super) struct Playback {
    pub identity: Identity,
    touched: Arc<Mutex<Instant>>,
}

pub(super) struct Reading(Arc<Mutex<Instant>>);

impl Playback {
    pub fn reading(self) -> Reading {
        Reading(self.touched)
    }
}

impl Drop for Reading {
    fn drop(&mut self) {
        *self.0.lock() = Instant::now();
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Direct {
    link: String,
    index: usize,
    #[serde(rename = "play")]
    _play: String,
}

fn target(app: &App, uri: &Uri) -> Option<(String, usize)> {
    let path = uri.path();
    if path == "/stream" || path.starts_with("/stream/") {
        let direct = axum::extract::Query::<Direct>::try_from_uri(uri).ok()?;
        return Some((hash_id(&direct.link).ok()?, direct.index));
    }
    if let Some(file) = path.strip_prefix("/play/") {
        let (hash, index) = file.split_once('/')?;
        return Some((hash_id(hash).ok()?, index.parse().ok()?));
    }
    #[cfg(feature = "external-media")]
    if let Some(item) = path.strip_prefix("/gst/") {
        return crate::http::hls::player_target(app, item, uri);
    }
    #[cfg(not(feature = "external-media"))]
    let _ = app;
    None
}

pub(super) fn resume(app: &App, request: &Request, client: Client) -> Option<Playback> {
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return None;
    }
    let ip = client.ip?;
    let (hash, index) = target(app, request.uri())?;
    let active = app.library.active(&hash)?;
    if index == 0 || !active.has_file(index) {
        return None;
    }
    let headers = request.headers();
    let origin = headers.get(header::ORIGIN);
    let agent = headers
        .get(header::USER_AGENT)
        .map_or(&[][..], HeaderValue::as_bytes);
    let reader: ReaderId = digest::digest(&digest::SHA256, agent)
        .as_ref()
        .try_into()
        .ok()?;
    let time = now();
    let mut state = app.security.state.lock();
    let mut candidates = state.live.values_mut().filter_map(|visit| {
        if visit.client.ip != Some(ip)
            || visit.handoffs.0.is_empty()
            || visit.expired(time, &app.security.streams)
            || visit.identity.revoked.is_cancelled()
        {
            return None;
        }
        let grant = visit.handoffs.0.iter_mut().find(|grant| {
            grant.matches(&active, app.secure)
                && grant.valid()
                && origin.is_none_or(|site| grant.origin.as_deref() == Some(site.as_bytes()))
                && grant.index.is_none_or(|file| file == index)
                && grant.accepts(&reader)
        })?;
        Some((grant, &visit.identity, &mut visit.seen))
    });
    // Never choose an account at random behind a shared NAT.
    let (grant, identity, seen) = candidates.next()?;
    if candidates.next().is_some() {
        return None;
    }
    if request.method() == Method::GET {
        grant.index = Some(index);
        if !grant.readers.contains(&reader) {
            grant.readers.push(reader);
        }
    }
    *seen = time;
    let mut identity = identity.clone();
    identity.role = Role::Viewer;
    Some(Playback {
        identity,
        touched: grant.touched.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_read_resets_the_idle_deadline_only_when_it_finishes() {
        let expired = Instant::now() - IDLE - Duration::from_secs(1);
        let grant = Grant {
            active: Weak::new(),
            secure: true,
            origin: None,
            index: Some(1),
            picked_file: true,
            selected: expired,
            readers: vec![[1; 32]],
            touched: Arc::new(Mutex::new(expired)),
        };
        assert!(!grant.valid());
        let read = Reading(grant.touched.clone());
        assert!(grant.valid());
        assert!(grant.accepts(&[1; 32]));
        assert!(!grant.accepts(&[2; 32]));
        assert_eq!(*grant.touched.lock(), expired);
        drop(read);
        assert!(grant.valid());
    }
}
