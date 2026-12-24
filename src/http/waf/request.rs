//! One observation per request, including requests rejected before routing.
//! Store registered route patterns and known commands only. In particular,
//! never copy the raw URI, body, User-Agent or credentials into an event.

use std::{
    net::IpAddr,
    sync::{Arc, OnceLock},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    extract::{MatchedPath, Request},
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
};

use super::{DEFAULT_DENY, Filter, Site, activity::Event, agents::Client, protection::trap_match};

#[derive(Clone, Copy)]
struct Operation {
    name: &'static str,
    target_ip: Option<IpAddr>,
    minutes: Option<u16>,
}

#[derive(Clone, Default)]
pub(in crate::http) struct Action(Arc<OnceLock<Operation>>);

impl Action {
    // Handlers already decoded and normalized their commands. Do not buffer
    // the request again, and never accept arbitrary action names in the log.
    pub(in crate::http) fn record(&self, value: &str) {
        const KNOWN: &[&str] = &[
            "get",
            "list",
            "summary",
            "set",
            "defaults",
            "def",
            "add",
            "rem",
            "wipe",
            "magnet",
            "drop",
            "drop_active",
            "stats",
            "play",
            "playlink",
            "m3u",
            "stat",
            "preload",
            "save",
            "clear",
            "check",
            "install",
            "cancel",
        ];
        if let Some(&known) = KNOWN.iter().find(|&&name| name == value) {
            let _ = self.0.set(Operation {
                name: known,
                target_ip: None,
                minutes: None,
            });
        }
    }

    pub(super) fn block(&self, ip: IpAddr, minutes: Option<u16>) {
        let _ = self.0.set(Operation {
            name: if minutes.is_some() { "ban" } else { "unban" },
            target_ip: Some(ip),
            minutes,
        });
    }
}

pub(in crate::http) struct Trace<'a> {
    filter: &'a Filter,
    finished: bool,
    started: Instant,
    ip: Option<IpAddr>,
    method: &'static str,
    route: Option<MatchedPath>,
    site: Site,
    client: Client,
    action: Option<Action>,
    trap: Option<String>,
    auto_ban: bool,
    range: bool,
    pub(in crate::http) robots_disallow: bool,
    pub(in crate::http) reason: Option<&'static str>,
    pub(in crate::http) account: Option<String>,
    pub(in crate::http) admin: bool,
}

fn method_name(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::POST => "POST",
        Method::OPTIONS => "OPTIONS",
        Method::PUT => "PUT",
        Method::PATCH => "PATCH",
        Method::DELETE => "DELETE",
        Method::CONNECT => "CONNECT",
        Method::TRACE => "TRACE",
        _ if method.as_str() == "PROPFIND" => "PROPFIND",
        _ => "OTHER",
    }
}

pub(super) fn playback(route: &str) -> bool {
    matches!(
        route,
        "/stream" | "/stream/" | "/stream/{*file}" | "/play/{hash}/{id}"
    ) || route.starts_with("/gst/{id}/")
        || route.starts_with("/subs/")
        || route.starts_with("/files/")
        || route.starts_with("/dav/")
        || route.starts_with("/dlna/")
        || route.starts_with("/playlist")
}

impl<'a> Trace<'a> {
    pub(in crate::http) fn client_name(&self) -> &'static str {
        self.client.name
    }

    pub(in crate::http) fn begin(
        filter: &'a Filter,
        request: &mut Request,
        ip: Option<IpAddr>,
    ) -> (Self, Option<Response>) {
        let started = Instant::now();
        let route = request.extensions().get::<MatchedPath>().cloned();
        let snapshot = filter.active.read().clone();
        let policy = &snapshot.config.protection;
        let headers = request.headers();
        let site = snapshot.site(headers);
        let (client, agent_denial) = snapshot.signatures.inspect(headers, &policy.bot_categories);
        let mut trace = Self {
            filter,
            finished: false,
            started,
            ip,
            method: method_name(request.method()),
            route,
            site,
            client,
            action: None,
            trap: None,
            auto_ban: false,
            range: headers.contains_key(header::RANGE),
            robots_disallow: policy.robots_disallow,
            reason: None,
            account: None,
            admin: false,
        };
        let response = if let Some(reason) = snapshot.ip_denial(ip) {
            trace.reject(reason, StatusCode::FORBIDDEN, None)
        } else if let Some(rule) = &trace.site.rule {
            let reason = if DEFAULT_DENY.binary_search(&rule.as_str()).is_ok() {
                "builtin_domain"
            } else {
                "domain"
            };
            trace.reject(reason, StatusCode::FORBIDDEN, None)
        } else if headers.get_all(header::ORIGIN).iter().nth(1).is_some() {
            trace.reject("origin", StatusCode::FORBIDDEN, None)
        } else if let Some(ban) = ip.and_then(|ip| filter.defense.lock().banned(ip, started)) {
            trace.reject("temporary_ban", StatusCode::FORBIDDEN, Some(ban.remaining))
        } else if policy.traps
            && trace.route.is_none()
            && let Some(trap) = trap_match(&snapshot.traps, request.uri().path())
        {
            trace.trap = Some(trap.to_owned());
            if let Some(ip) = ip {
                trace.auto_ban = filter.defense.lock().strike(ip, "trap", policy, started);
            }
            trace.reject("trap", StatusCode::NOT_FOUND, None)
        } else if let Some(reason) = agent_denial
            && !(policy.robots_disallow
                && reason == "bot_category"
                && trace.path() == "/robots.txt"
                && matches!(*request.method(), Method::GET | Method::HEAD))
        {
            trace.reject(reason, StatusCode::FORBIDDEN, None)
        } else if request.method() != Method::OPTIONS
            && !playback(trace.path())
            && let Some(ip) = ip
            && filter
                .defense
                .lock()
                .exceeds_rate(ip, policy.rate_limit, started)
        {
            trace.reject("rate", StatusCode::TOO_MANY_REQUESTS, Some(1))
        } else {
            if matches!(
                trace.path(),
                "/torrents"
                    | "/cache"
                    | "/viewed"
                    | "/settings"
                    | "/updates"
                    | "/gst/settings"
                    | "/waf/control"
                    | "/stream"
                    | "/stream/"
                    | "/stream/{*file}"
            ) {
                let action = Action::default();
                request.extensions_mut().insert(action.clone());
                trace.action = Some(action);
            }
            None
        };
        (trace, response)
    }

    fn path(&self) -> &str {
        self.route.as_ref().map_or("/*", MatchedPath::as_str)
    }

    fn reject(
        &mut self,
        reason: &'static str,
        status: StatusCode,
        retry: Option<u64>,
    ) -> Option<Response> {
        self.reason = Some(reason);
        let mut response = status.into_response();
        if let Some(seconds) = retry {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, seconds.into());
        }
        Some(response)
    }

    pub(in crate::http) fn bad_credentials(&mut self) {
        if let Some(ip) = self.ip {
            let active = self.filter.active.read();
            self.auto_ban = self.filter.defense.lock().strike(
                ip,
                "credentials",
                &active.config.protection,
                Instant::now(),
            );
        }
        self.reason = Some("credentials");
    }

    pub(in crate::http) fn finish(mut self, status: StatusCode) {
        self.finished = true;
        self.record(status);
    }

    fn record(&mut self, status: StatusCode) {
        let path = self.path();
        // Looking at the journal must not generate a stream of journal reads.
        if path == "/waf/activity" && status.is_success() {
            return;
        }
        let operation = self.action.as_ref().and_then(|action| action.0.get());
        let action = operation.map(|op| op.name);
        if path == "/waf/control" && action == Some("clear") && status.is_success() {
            return;
        }
        let reason = self.reason.unwrap_or(match status {
            StatusCode::FORBIDDEN => "handler_denied",
            StatusCode::UNAUTHORIZED => "auth_required",
            StatusCode::TOO_MANY_REQUESTS => "rate",
            StatusCode::NOT_FOUND if self.route.is_none() => "unmatched",
            _ if status.is_client_error() || status.is_server_error() => "error",
            _ => "allowed",
        });
        let denied = matches!(status.as_u16(), 401 | 403 | 429) || reason == "trap";
        let snapshot = self.filter.active.read();
        let mode = snapshot.config.protection.journal;
        if !mode.records(denied, self.client.is_bot(), status.as_u16()) {
            return;
        }
        if playback(path) || path == "/torrents" {
            // Use only registered route templates and coarse client names.
            // A playback trace must never include the URI, address or account.
            tracing::debug!(
                target: "crabserver::playback",
                method = self.method,
                route = path,
                action = action.unwrap_or("-"),
                client = self.client.name,
                range = self.range,
                status = status.as_u16(),
                reason,
                "player request"
            );
        }
        let now = Instant::now();
        let event = Event {
            id: 0,
            time: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            completed: now,
            elapsed_ms: now.saturating_duration_since(self.started).as_millis() as u64,
            ip: self.ip,
            method: self.method,
            route: path.to_owned(),
            action,
            target_ip: operation.and_then(|op| op.target_ip),
            minutes: operation.and_then(|op| op.minutes),
            range: self.range,
            client: self.client,
            account: self.account.take(),
            admin: self.admin,
            site: std::mem::take(&mut self.site),
            status: status.as_u16(),
            reason,
            trap: self.trap.take(),
            denied,
            auto_ban: self.auto_ban,
        };
        self.filter.log.lock().push(event);
    }
}

impl Drop for Trace<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        // A player can cancel a pending read before headers are ready.
        // 499 is an internal journal marker. Nothing is sent to the client.
        if std::thread::panicking() {
            self.reason = Some("error");
            self.record(StatusCode::INTERNAL_SERVER_ERROR);
        } else {
            self.reason = Some("cancelled");
            self.record(StatusCode::from_u16(499).expect("valid HTTP status"));
        }
    }
}
