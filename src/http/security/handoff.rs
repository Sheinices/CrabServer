//! A TV app authenticates the file picker, then opens a different player.
//! Keep the short-lived permission inside the originating login session.

use std::{
    collections::{HashMap, VecDeque},
    net::IpAddr,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use axum::{
    extract::Request,
    http::{HeaderValue, Method, Uri, header},
};
use parking_lot::Mutex;
use ring::digest;
use serde::{Deserialize, Serialize};

use super::{
    Role,
    sessions::{self, Client, Identity, Kind, State, now},
};
use crate::{
    http::{ApiError, App, Result},
    library::Active,
    links::hash_id,
};

const IDLE: Duration = Duration::from_secs(120);
const MAX_GRANTS: usize = 4;
const MAX_TICKETS: usize = 256;
const MAX_READERS: usize = 4;
type ReaderId = [u8; 32];
type TicketId = [u8; 32];

#[derive(Serialize)]
pub(in crate::http) struct Link {
    ticket: String,
    expires_in: u64,
}

fn ticket_id(value: &str) -> TicketId {
    digest::digest(&digest::SHA256, value.as_bytes())
        .as_ref()
        .try_into()
        .expect("SHA-256 digest length")
}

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

    fn grants<'a>(&self, state: &'a mut State) -> Option<&'a mut Grants> {
        let visit = state
            .live
            .values_mut()
            .find(|v| v.identity.id == self.session)?;
        if visit.identity.kind == Kind::Browser || visit.identity.revoked.is_cancelled() {
            return None;
        }
        Some(&mut visit.handoffs)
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
        let Some(grants) = self.grants(&mut state) else {
            return;
        };
        let origin = self.origin.as_ref().map(HeaderValue::as_bytes);
        grants.select(&active, app.secure, origin, index);
    }

    // A backend can select one file for a player on a different network.
    // The target address never replaces the address used for authentication or WAF.
    pub(in crate::http) async fn issue(
        &self,
        app: &App,
        hash: &str,
        index: i32,
        ip: Option<IpAddr>,
    ) -> Result<Link> {
        if !super::secure_cookie(app) || app.filter.strict_playback() {
            return Err(sessions::forbidden());
        }
        let ip = ip
            .map(|ip| ip.to_canonical())
            .filter(|ip| !ip.is_loopback() && !ip.is_unspecified() && !ip.is_multicast())
            .filter(|ip| !matches!(ip, IpAddr::V4(v4) if v4.is_broadcast()))
            .ok_or_else(|| ApiError::bad("a single remote player_ip is required"))?;
        let index = usize::try_from(index)
            .ok()
            .filter(|&n| n > 0)
            .ok_or_else(|| ApiError::bad("a positive file_index is required"))?;
        let active = app.library.active(hash).ok_or_else(ApiError::missing)?;
        let metadata = active.metadata().await.map_err(ApiError::timeout)?;
        if metadata.file(index).is_none() {
            return Err(ApiError::bad("invalid file_index"));
        }
        if app.filter.strict_playback() {
            return Err(sessions::forbidden());
        }
        let ticket = sessions::secret_token()?;
        let mut state = app.security.state.lock();
        let grants = self.grants(&mut state).ok_or_else(sessions::forbidden)?;
        grants.expire_tickets();
        if grants.tickets.len() >= MAX_TICKETS {
            return Err(ApiError::busy("too many active playback links"));
        }
        grants.tickets.insert(
            ticket_id(&ticket),
            Ticket {
                ip,
                grant: Grant::new(&active, app.secure, None, Some(index)),
                _metadata: active.retain_metadata(),
            },
        );
        Ok(Link {
            ticket,
            expires_in: IDLE.as_secs(),
        })
    }
}

struct Ticket {
    ip: IpAddr,
    grant: Grant,
    _metadata: Arc<()>,
}

#[derive(Default)]
pub(super) struct Grants {
    local: VecDeque<Grant>,
    tickets: HashMap<TicketId, Ticket>,
}

impl Grants {
    pub(super) fn expire_tickets(&mut self) {
        self.tickets.retain(|_, entry| entry.grant.live());
    }

    fn select(
        &mut self,
        active: &Arc<Active>,
        secure: bool,
        origin: Option<&[u8]>,
        index: Option<usize>,
    ) {
        self.local.retain(Grant::live);
        let same_source =
            |grant: &Grant| grant.matches(active, secure) && grant.origin.as_deref() == origin;
        // The same get command opens the file picker and polls preload progress.
        // A poll must not widen the selected index or detach a long Range read.
        if index.is_none()
            && let Some(current) = self.local.iter_mut().find(|grant| same_source(grant))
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
        self.local.retain(|grant| {
            !grant.matches(active, secure)
                || (same_source(grant)
                    && index.is_some()
                    && grant.index != index
                    && !grant.readers.is_empty())
        });
        self.local
            .push_front(Grant::new(active, secure, origin, index));
        self.local.truncate(MAX_GRANTS);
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
    fn new(
        active: &Arc<Active>,
        secure: bool,
        origin: Option<&[u8]>,
        index: Option<usize>,
    ) -> Self {
        let selected = Instant::now();
        Self {
            active: Arc::downgrade(active),
            secure,
            // Do not keep the original HTTP receive buffer alive with the grant.
            origin: origin.map(<[u8]>::to_vec),
            index,
            picked_file: index.is_some(),
            selected,
            readers: Vec::new(),
            touched: Arc::new(Mutex::new(selected)),
        }
    }

    fn live(&self) -> bool {
        self.active.strong_count() > 0 && self.valid()
    }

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
    ticket: Option<String>,
    #[serde(rename = "play")]
    _play: String,
}

fn target(app: &App, uri: &Uri) -> Option<(String, usize, Option<TicketId>)> {
    let path = uri.path();
    if path == "/stream" || path.starts_with("/stream/") {
        let direct = axum::extract::Query::<Direct>::try_from_uri(uri).ok()?;
        let ticket = direct.ticket.as_deref().map(ticket_id);
        return Some((hash_id(&direct.link).ok()?, direct.index, ticket));
    }
    if let Some(file) = path.strip_prefix("/play/") {
        let (hash, index) = file.split_once('/')?;
        return Some((hash_id(hash).ok()?, index.parse().ok()?, None));
    }
    #[cfg(feature = "external-media")]
    if let Some(item) = path.strip_prefix("/gst/") {
        let (hash, index) = crate::http::hls::player_target(app, item, uri)?;
        return Some((hash, index, None));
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
    let (hash, index, ticket) = target(app, request.uri())?;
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
        if ticket.is_none() && (visit.client.ip != Some(ip) || visit.handoffs.local.is_empty()) {
            return None;
        }
        if visit.expired(time, &app.security.streams) || visit.identity.revoked.is_cancelled() {
            return None;
        }
        let matches = |grant: &Grant| {
            grant.matches(&active, app.secure)
                && grant.valid()
                && grant.index.is_none_or(|file| file == index)
                && grant.accepts(&reader)
        };
        let grant = if let Some(key) = &ticket {
            let entry = visit.handoffs.tickets.get_mut(key)?;
            if entry.ip != ip || !matches(&entry.grant) {
                return None;
            }
            &mut entry.grant
        } else {
            visit.handoffs.local.iter_mut().find(|grant| {
                matches(grant)
                    && origin.is_none_or(|site| grant.origin.as_deref() == Some(site.as_bytes()))
            })?
        };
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
