use std::{
    collections::{HashMap, VecDeque},
    net::IpAddr,
    path::PathBuf,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, ensure};
use axum::http::{HeaderMap, StatusCode, header};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use parking_lot::Mutex;
use ring::hmac;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::{
    http::{ApiError, Result},
    library::Library,
};

use super::{
    accounts::{self, Account, Accounts, Role, random},
    factor::digest_hex,
    streams::Streams,
};

const HISTORY_SIZE: usize = if crate::ROUTER_LITE { 16 } else { 256 };
const MAX_SESSIONS: usize = if crate::ROUTER_LITE { 24 } else { 512 };
pub(super) const COOKIE_TTL: u64 = 12 * 60 * 60;
const CACHE_TTL: u64 = 30 * 60;

#[derive(Clone, Copy)]
pub(in crate::http) struct Client {
    pub ip: Option<IpAddr>,
    pub agent: &'static str,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(in crate::http) enum Kind {
    Basic,
    Browser,
    Device,
}

#[derive(Clone)]
pub(in crate::http) struct Identity {
    pub id: String,
    pub name: String,
    pub role: Role,
    pub device: Option<String>,
    pub kind: Kind,
    pub max_streams: u16,
    pub revoked: CancellationToken,
}

pub(super) struct Pending {
    pub secret: String,
    pub until: u64,
}

pub(super) struct Visit {
    pub identity: Identity,
    pub client: Client,
    pub started: u64,
    pub seen: u64,
    pub pending: Option<Pending>,
    pub handoffs: super::handoff::Grants,
}

impl Visit {
    pub(super) fn expired(&self, now: u64, streams: &Streams) -> bool {
        if self.identity.kind == Kind::Browser {
            now >= self.started + COOKIE_TTL
        } else {
            // A TV can read an entire film with a single GET. Keep the
            // credential revocable until the last open response finishes.
            now >= self.seen + CACHE_TTL && !streams.in_use(&self.identity.id)
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub(super) struct Event {
    at: u64,
    ip: Option<IpAddr>,
    client: String,
    user: Option<String>,
    kind: Kind,
    success: bool,
}

pub(super) struct State {
    pub users: Arc<Accounts>,
    pub live: HashMap<[u8; 32], Visit>,
    pub history: VecDeque<Event>,
    revision: u64,
    saved_revision: u64,
}

impl State {
    fn record(&mut self, client: Client, kind: Kind, user: Option<&str>) {
        self.history.push_front(Event {
            at: now(),
            ip: client.ip,
            client: client.agent.into(),
            user: user.map(str::to_owned),
            kind,
            success: user.is_some(),
        });
        self.history.truncate(HISTORY_SIZE);
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn invalidate(&mut self, mut filter: impl FnMut(&Identity) -> bool) {
        self.live.retain(|_, visit| {
            if filter(&visit.identity) {
                visit.identity.revoked.cancel();
                false
            } else {
                true
            }
        });
    }

    fn expire(&mut self, time: u64, streams: &Streams) {
        self.live.retain(|_, visit| {
            if visit.pending.as_ref().is_some_and(|p| p.until <= time) {
                visit.pending = None;
            }
            if visit.expired(time, streams) {
                visit.identity.revoked.cancel();
                return false;
            }
            visit.handoffs.expire_tickets();
            true
        });
    }
}

pub(in crate::http) struct Security {
    pub(super) state: Mutex<State>,
    pub(super) edits: AsyncMutex<()>,
    pub(super) streams: Streams,
    pub(super) enabled: bool,
    pub(super) managed: bool,
    pub(super) writable: bool,
    path: PathBuf,
    pepper: hmac::Key,
    embedded: Option<[u8; 32]>,
    workers: Arc<Semaphore>,
    queue: Arc<Semaphore>,
}

pub(super) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(super) fn forbidden() -> ApiError {
    ApiError(StatusCode::FORBIDDEN, "access denied".into())
}

pub(super) fn unauthorized() -> ApiError {
    ApiError(StatusCode::UNAUTHORIZED, "invalid credentials".into())
}

pub(in crate::http) fn cookie_name(secure: bool) -> &'static str {
    if secure {
        "__Host-crab_session"
    } else {
        "crab_session"
    }
}

pub(super) fn session_cookie(headers: &HeaderMap, secure: bool) -> Option<&str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|v| v.trim().split_once('='))
        .find_map(|(name, value)| (name == cookie_name(secure)).then_some(value))
}

fn keyed(key: &hmac::Key, parts: &[&[u8]]) -> [u8; 32] {
    let mut context = hmac::Context::with_key(key);
    for part in parts {
        context.update(&(part.len() as u64).to_be_bytes());
        context.update(part);
    }
    let mut result = [0; 32];
    result.copy_from_slice(context.sign().as_ref());
    result
}

pub(super) fn secret_token() -> anyhow::Result<String> {
    Ok(URL_SAFE_NO_PAD.encode(random::<32>()?))
}

impl Security {
    pub(in crate::http) fn clear_handoffs(&self) {
        for visit in self.state.lock().live.values_mut() {
            visit.handoffs = Default::default();
        }
    }

    #[cfg(feature = "external-media")]
    pub(in crate::http) fn finish_hls(&self, identity: &Identity, id: &str) -> bool {
        self.streams.finish_hls(identity, id)
    }

    pub(in crate::http) fn new(library: &Library) -> anyhow::Result<Self> {
        let args = &library.args;
        if args.lan_guests.is_some() {
            ensure!(
                args.lan
                    && args.embedded.is_none()
                    && !args.http_players.is_empty()
                    && args.http_players.iter().all(|block| {
                        matches!(block, ipnet::IpNet::V4(net)
                            if net.network().is_private() && net.broadcast().is_private())
                    }),
                "--lan-guests requires --lan and private IPv4 networks in --http-players"
            );
        }
        if !args.http_players.is_empty() {
            ensure!(
                args.ssl
                    && args.httpauth
                    && !args.https_only
                    && !args.force_https
                    && !args.http_media
                    && !args.public_media
                    && args.trusted_proxy.is_none()
                    && args
                        .public_url
                        .as_ref()
                        .is_none_or(|url| url.scheme() == "https"),
                "--http-players requires direct HTTPS, authentication and private media"
            );
        }
        if let Some(proxy) = args.trusted_proxy {
            ensure!(
                args.httpauth && !proxy.is_unspecified() && !proxy.is_multicast(),
                "--trusted-proxy requires --httpauth and a specific proxy IP"
            );
        }
        if let Some(url) = &args.public_url {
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
        let path = args.path.join("accs.db");
        let pepper = hmac::Key::new(hmac::HMAC_SHA256, &random::<32>()?);
        let mut embedded = None;
        #[cfg(feature = "router-lite")]
        let lite_users = {
            ensure!(
                args.httpauth && !args.public_media && args.embedded.is_none(),
                "Lite requires private media and standalone authentication"
            );
            Some(super::lite::load(&args.path)?)
        };
        #[cfg(not(feature = "router-lite"))]
        let lite_users = None;
        let users = if let Some(users) = lite_users {
            users
        } else if !args.httpauth {
            Accounts::new()
        } else if let Some(account) = &args.embedded_account {
            ensure!(
                accounts::valid_name(&account.0) && !account.1.is_empty(),
                "invalid embedded account"
            );
            embedded = Some(keyed(
                &pepper,
                &[account.0.as_bytes(), account.1.as_bytes()],
            ));
            Accounts::from([(
                account.0.clone(),
                Account::new(String::new(), Role::Admin, 0),
            )])
        } else {
            accounts::load(&path, args.rdb)?
        };
        let managed = !crate::ROUTER_LITE && args.httpauth && embedded.is_none();
        let mut history: VecDeque<Event> = if managed {
            library.store.load("login_history")?
        } else {
            VecDeque::new()
        };
        history.truncate(HISTORY_SIZE);
        Ok(Self {
            state: Mutex::new(State {
                users: Arc::new(users),
                live: HashMap::new(),
                history,
                revision: 0,
                saved_revision: 0,
            }),
            edits: AsyncMutex::new(()),
            streams: Streams::default(),
            enabled: args.httpauth,
            managed,
            writable: managed && !args.rdb,
            path,
            pepper,
            embedded,
            workers: Arc::new(Semaphore::new(2)),
            queue: Arc::new(Semaphore::new(16)),
        })
    }

    pub(in crate::http) async fn maintain(&self, library: &Library) {
        self.streams.expire();
        self.state.lock().expire(now(), &self.streams);
        self.flush_history(library).await;
    }

    pub(in crate::http) async fn flush_history(&self, library: &Library) {
        let (history, revision) = {
            let state = self.state.lock();
            if !self.writable || state.saved_revision == state.revision {
                return;
            }
            (state.history.clone(), state.revision)
        };
        match library.store.save("login_history", &history).await {
            Ok(()) => self.state.lock().saved_revision = revision,
            Err(error) => tracing::warn!(%error, "could not save login history"),
        }
    }

    // All callers hold edits for the complete read/change/persist transaction.
    pub(super) async fn commit(
        &self,
        users: Accounts,
        revoke: impl Fn(&Identity) -> bool,
    ) -> Result<()> {
        if !self.writable {
            return Err(forbidden());
        }
        let path = self.path.clone();
        let users = tokio::task::spawn_blocking(move || {
            accounts::save(&path, &users)?;
            Ok::<_, anyhow::Error>(users)
        })
        .await
        .context("account storage task failed")??;
        let mut state = self.state.lock();
        state.users = Arc::new(users);
        state.invalidate(revoke);
        Ok(())
    }

    // Cap both simultaneous Argon2 allocations and requests waiting for one.
    // The blocking task owns the permits even if the client disconnects.
    pub(super) async fn password_work<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T> {
        let queued = self
            .queue
            .clone()
            .try_acquire_owned()
            .map_err(|_| ApiError::busy("login queue full"))?;
        let running = self
            .workers
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ApiError::busy("login unavailable"))?;
        Ok(tokio::task::spawn_blocking(move || {
            let _capacity = (queued, running);
            job()
        })
        .await
        .context("password task failed")?)
    }

    pub(super) async fn check_password(
        &self,
        users: &Accounts,
        name: &str,
        password: Zeroizing<String>,
    ) -> Result<bool> {
        use subtle::ConstantTimeEq;
        if let Some(tag) = self.embedded {
            return Ok(bool::from(
                keyed(&self.pepper, &[name.as_bytes(), password.as_bytes()]).ct_eq(&tag),
            ));
        }
        // Verify a real hash on an unknown login as well.
        let account = users.get(name);
        let Some(candidate) = account.or_else(|| users.values().next()) else {
            return Ok(false);
        };
        let hash = candidate.password_hash.clone();
        let enabled = account.is_some_and(|user| !user.disabled);
        #[cfg(feature = "router-lite")]
        if crate::ROUTER_LITE {
            return Ok(super::lite::verify(&hash, &password) && enabled);
        }
        let valid = self
            .password_work(move || accounts::verify(&hash, password.as_bytes()))
            .await?;
        Ok(valid && enabled)
    }

    fn cached(&self, key: &[u8; 32], client: Client) -> Option<Identity> {
        let mut state = self.state.lock();
        let visit = state.live.get_mut(key)?;
        let time = now();
        if visit.expired(time, &self.streams) {
            visit.identity.revoked.cancel();
            state.live.remove(key);
            return None;
        }
        visit.client = client;
        visit.seen = time;
        Some(visit.identity.clone())
    }

    fn start(
        &self,
        key: [u8; 32],
        client: Client,
        name: &str,
        kind: Kind,
        device_id: Option<&str>,
        users: &Arc<Accounts>,
    ) -> Result<Identity> {
        let mut state = self.state.lock();
        if !Arc::ptr_eq(&state.users, users) {
            return Err(unauthorized());
        }
        if let Some(active) = state.live.get(&key) {
            return Ok(active.identity.clone());
        }
        let user = users
            .get(name)
            .filter(|u| !u.disabled)
            .ok_or_else(unauthorized)?;
        let role = if let Some(id) = device_id {
            let device = user
                .devices
                .iter()
                .find(|d| d.id == id)
                .ok_or_else(unauthorized)?;
            user.device_role(device)
        } else {
            user.role
        };
        let time = now();
        if state.live.len() >= MAX_SESSIONS {
            state.expire(time, &self.streams);
            if state.live.len() >= MAX_SESSIONS {
                return Err(ApiError::busy("session limit reached"));
            }
        }
        let identity = Identity {
            id: uuid::Uuid::new_v4().simple().to_string(),
            name: name.into(),
            role,
            kind,
            device: device_id.map(str::to_owned),
            max_streams: user.max_streams,
            revoked: CancellationToken::new(),
        };
        state.record(client, kind, Some(name));
        state.live.insert(
            key,
            Visit {
                identity: identity.clone(),
                client,
                started: time,
                seen: time,
                pending: None,
                handoffs: Default::default(),
            },
        );
        Ok(identity)
    }

    pub(super) fn failure(&self, client: Client, kind: Kind) {
        self.state.lock().record(client, kind, None);
    }

    pub(super) async fn authenticate(
        &self,
        headers: &HeaderMap,
        client: Client,
        secure: bool,
    ) -> Result<Option<Identity>> {
        if !self.enabled {
            return Ok(None);
        }
        let Some(value) = headers.get(header::AUTHORIZATION) else {
            return Ok(session_cookie(headers, secure).and_then(|secret| {
                let key = keyed(&self.pepper, &[b"cookie", secret.as_bytes()]);
                self.cached(&key, client)
            }));
        };
        let Some((scheme, token)) = value.to_str().ok().and_then(|v| v.split_once(' ')) else {
            return Ok(None);
        };
        if token.len() > 8192 {
            return Ok(None);
        }
        let ip = client.ip.map(|ip| ip.to_string()).unwrap_or_default();
        let agent = headers
            .get(header::USER_AGENT)
            .map(|v| v.as_bytes())
            .unwrap_or_default();
        let key = keyed(
            &self.pepper,
            &[b"header", value.as_bytes(), ip.as_bytes(), agent],
        );
        if let Some(identity) = self.cached(&key, client) {
            return Ok(Some(identity));
        }
        let users = self.state.lock().users.clone();
        let bearer = scheme.eq_ignore_ascii_case("bearer");
        let mut decoded = Zeroizing::new(Vec::new());
        let (login, secret) = if bearer {
            (None, token)
        } else if scheme.eq_ignore_ascii_case("basic") {
            if STANDARD.decode_vec(token, &mut decoded).is_err() {
                return Ok(None);
            }
            let Some((name, password)) = std::str::from_utf8(&decoded)
                .ok()
                .and_then(|v| v.split_once(':'))
            else {
                return Ok(None);
            };
            (Some(name), password)
        } else {
            return Ok(None);
        };
        if secret.starts_with("cs1_") && secret.len() == 47 {
            let digest = digest_hex(secret);
            for (name, user) in users.iter() {
                if user.disabled || login.is_some_and(|expected| expected != name) {
                    continue;
                }
                if let Some(device) = user.devices.iter().find(|d| d.digest == digest) {
                    return self
                        .start(key, client, name, Kind::Device, Some(&device.id), &users)
                        .map(Some);
                }
            }
        }
        if let Some(name) = login
            && self
                .check_password(&users, name, Zeroizing::new(secret.into()))
                .await?
            && users[name].totp.is_none()
        {
            return self
                .start(key, client, name, Kind::Basic, None, &users)
                .map(Some);
        }
        Ok(None)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Login {
    name: String,
    password: String,
    #[serde(default)]
    code: String,
}

fn session_header(app: &crate::http::App, secret: &str, age: u64) -> String {
    let secure = super::secure_cookie(app);
    let flag = if secure { "; Secure" } else { "" };
    format!(
        "{}={secret}; Path=/; Max-Age={age}; HttpOnly; SameSite=Strict{flag}",
        cookie_name(secure)
    )
}

pub(in crate::http) async fn login(
    axum::extract::State(app): axum::extract::State<crate::http::App>,
    axum::Extension(client): axum::Extension<Client>,
    body: axum::body::Bytes,
) -> Result<axum::response::Response> {
    use axum::{Json, response::IntoResponse};

    let security = &app.security;
    if !security.enabled {
        return Err(forbidden());
    }
    let login: Login =
        serde_json::from_slice(&body).map_err(|_| ApiError::bad("invalid request"))?;
    let password = Zeroizing::new(login.password);
    let users = security.state.lock().users.clone();
    if password.len() > 4096
        || !security
            .check_password(&users, &login.name, password)
            .await?
    {
        return Err(unauthorized());
    }
    let _edit = security.edits.lock().await;
    if !Arc::ptr_eq(&users, &security.state.lock().users) {
        return Err(unauthorized());
    }
    if users[&login.name].totp.is_some() {
        if login.code.is_empty() {
            return Ok(Json(serde_json::json!({"second_factor": true})).into_response());
        }
        let mut next = (*users).clone();
        let factor = next
            .get_mut(&login.name)
            .and_then(|u| u.totp.as_mut())
            .ok_or_else(unauthorized)?;
        if !factor.consume(login.code.trim(), now()) {
            return Err(unauthorized());
        }
        security.commit(next, |_| false).await?;
    }
    let secret = secret_token()?;
    let key = keyed(&security.pepper, &[b"cookie", secret.as_bytes()]);
    let current = security.state.lock().users.clone();
    let identity = security.start(key, client, &login.name, Kind::Browser, None, &current)?;
    Ok((
        [(
            header::SET_COOKIE,
            session_header(&app, &secret, COOKIE_TTL),
        )],
        Json(serde_json::json!({"role": identity.role})),
    )
        .into_response())
}

pub(in crate::http) async fn logout(
    axum::extract::State(app): axum::extract::State<crate::http::App>,
    axum::Extension(identity): axum::Extension<Identity>,
) -> impl axum::response::IntoResponse {
    app.security
        .state
        .lock()
        .invalidate(|item| item.id == identity.id);
    (
        StatusCode::NO_CONTENT,
        [(header::SET_COOKIE, session_header(&app, "", 0))],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};

    fn visit(kind: Kind) -> Visit {
        Visit {
            identity: Identity {
                id: "current".into(),
                name: "viewer".into(),
                role: Role::Viewer,
                device: None,
                kind,
                max_streams: 1,
                revoked: CancellationToken::new(),
            },
            client: Client {
                ip: None,
                agent: "Player",
            },
            started: 0,
            seen: 0,
            pending: None,
            handoffs: Default::default(),
        }
    }

    #[test]
    fn a_long_response_keeps_player_credentials_revocable_until_drop() {
        for kind in [Kind::Device, Kind::Basic, Kind::Browser] {
            let visit = visit(kind);
            let streams = Streams::default();
            let request = Request::get("/play/movie/1").body(Body::empty()).unwrap();
            let lease = streams.reserve(&visit.identity, &request).unwrap().unwrap();
            assert_eq!(visit.expired(COOKIE_TTL, &streams), kind == Kind::Browser);
            drop(lease);
            assert!(visit.expired(COOKIE_TTL, &streams));
        }
    }

    #[tokio::test]
    async fn revocation_cancels_the_wait_for_the_first_piece() {
        let visit = visit(Kind::Device);
        let streams = Streams::default();
        let request = Request::get("/play/movie/1").body(Body::empty()).unwrap();
        let lease = streams.reserve(&visit.identity, &request).unwrap().unwrap();
        let response = lease.serve(std::future::pending());
        tokio::pin!(response);
        assert!(futures_util::poll!(&mut response).is_pending());
        visit.identity.revoked.cancel();
        assert_eq!(response.await.status(), StatusCode::UNAUTHORIZED);
        assert!(!streams.in_use(&visit.identity.id));
    }

    #[cfg(feature = "external-media")]
    #[tokio::test]
    async fn stopping_hls_releases_only_the_callers_slot_after_the_last_segment() {
        let visit = visit(Kind::Device);
        let identity = &visit.identity;
        let mut other = identity.clone();
        other.id = "another".into();
        let streams = Streams::default();
        let hash = "a".repeat(40);
        let id = format!("{hash}.TV");
        let get = |path: &str| Request::get(path).body(Body::empty()).unwrap();
        let master = get(&format!("/gst/{}/master.m3u8?sid=TV", hash.to_uppercase()));
        let segment = get(&format!("/gst/{id}/seg/1.ts"));
        let heartbeat = get(&format!("/gst/{id}/heartbeat"));
        let next = get("/play/another/1");
        let ok = || std::future::ready(axum::response::Response::new(Body::empty()));

        let lease = streams.reserve(identity, &master).unwrap().unwrap();
        drop(lease.serve(ok()).await);
        assert_eq!(streams.count(&identity.name), 1);
        assert!(streams.reserve(identity, &heartbeat).unwrap().is_none());
        assert!(streams.reserve(identity, &next).is_err());
        assert!(!streams.finish_hls(&other, &id));

        let lease = streams.reserve(identity, &segment).unwrap().unwrap();
        let data = lease.serve(ok()).await;
        assert!(streams.finish_hls(identity, &id));
        assert!(streams.reserve(identity, &next).is_err());
        drop(data);
        assert_eq!(streams.count(&identity.name), 0);
        assert!(streams.reserve(identity, &next).unwrap().is_some());
    }
}
