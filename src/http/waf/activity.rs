//! Bounded, process-local security activity. No database or filesystem I/O
//! on the streaming path. Copy Arc handles before filtering or serializing.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Extension, Json,
    body::Bytes,
    extract::{ConnectInfo, Query, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    Action, ApiError, App, Result, Site, agents::Client, decode, protection::Mode,
    request::playback,
};

const CAPACITY: usize = 2048;
const RETENTION: Duration = Duration::from_secs(24 * 3600);

#[derive(Serialize)]
pub(super) struct Event {
    pub id: u64,
    pub time: u64,
    #[serde(skip)]
    pub completed: Instant,
    pub elapsed_ms: u64,
    pub ip: Option<IpAddr>,
    pub method: &'static str,
    pub route: String,
    pub action: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_ip: Option<IpAddr>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minutes: Option<u16>,
    pub range: bool,
    pub site: Site,
    pub client: Client,
    pub account: Option<String>,
    pub admin: bool,
    pub status: u16,
    pub reason: &'static str,
    pub trap: Option<String>,
    pub denied: bool,
    pub auto_ban: bool,
}

impl Mode {
    pub(super) fn records(self, denied: bool, bot: bool, status: u16) -> bool {
        match self {
            Self::All => true,
            Self::Security => denied || bot || status >= 400,
            Self::Off => false,
        }
    }
}

#[derive(Default)]
pub(super) struct Journal {
    events: VecDeque<Arc<Event>>,
    sequence: u64,
}

impl Journal {
    pub fn configure(&mut self, mode: Mode) {
        self.events
            .retain(|e| mode.records(e.denied, e.client.is_bot(), e.status));
    }

    pub fn push(&mut self, mut event: Event) {
        if self.events.len() >= CAPACITY {
            self.events.pop_front();
        }
        self.sequence += 1;
        event.id = self.sequence;
        self.events.push_back(Arc::new(event));
    }

    pub fn expire(&mut self, now: Instant) {
        while self
            .events
            .front()
            .is_some_and(|e| now.saturating_duration_since(e.completed) >= RETENTION)
        {
            self.events.pop_front();
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    #[default]
    All,
    Denied,
    Bots,
    Traps,
    Errors,
    Playback,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(in crate::http) struct Filters {
    kind: Kind,
    ip: Option<IpAddr>,
    site: Option<String>,
    bot: Option<String>,
    before: Option<u64>,
    limit: Option<usize>,
    q: String,
}

impl Filters {
    fn matches(&self, event: &Event) -> bool {
        if self.before.is_some_and(|id| event.id >= id)
            || self
                .ip
                .is_some_and(|ip| event.ip != Some(ip.to_canonical()))
            || self
                .site
                .as_ref()
                .is_some_and(|name| event.site.host.as_ref() != Some(name))
            || self.bot.as_ref().is_some_and(|name| {
                !event.client.is_bot() || !event.client.name.eq_ignore_ascii_case(name)
            })
        {
            return false;
        }
        let matches = match self.kind {
            Kind::All => true,
            Kind::Denied => event.denied,
            Kind::Bots => event.client.is_bot(),
            Kind::Traps => event.trap.is_some(),
            Kind::Errors => event.status >= 400 && !event.denied,
            Kind::Playback => playback(&event.route),
        };
        if !matches || self.q.is_empty() {
            return matches;
        }
        let q = &self.q;
        event.ip.is_some_and(|ip| ip.to_string().contains(q))
            || event.target_ip.is_some_and(|ip| ip.to_string().contains(q))
            || event.status.to_string().contains(q)
            || [
                event.route.as_str(),
                event.method,
                event.client.name,
                event.account.as_deref().unwrap_or_default(),
                event.action.unwrap_or_default(),
                event.reason,
                event.trap.as_deref().unwrap_or_default(),
                event.site.host.as_deref().unwrap_or_default(),
                event.site.rule.as_deref().unwrap_or_default(),
            ]
            .into_iter()
            .any(|s| s.to_lowercase().contains(q))
    }
}

#[derive(Serialize)]
struct Visitor {
    ip: IpAddr,
    latest: u64,
    client: Client,
    account: Option<String>,
    host: Option<String>,
    requests: usize,
    denied: usize,
    traps: usize,
    bots: usize,
    can_ban: bool,
}

#[derive(Serialize)]
struct Group<'a> {
    name: &'a str,
    latest: u64,
    requests: usize,
    denied: usize,
    traps: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    category: Option<super::agents::Category>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rule: Option<&'a str>,
}

impl<'a> Group<'a> {
    // Events arrive newest first. Keep metadata from the most recent hit.
    fn observe(groups: &mut HashMap<&'a str, Self>, event: &'a Event, name: &'a str, bot: bool) {
        let group = groups.entry(name).or_insert_with(|| Self {
            name,
            latest: event.time,
            requests: 0,
            denied: 0,
            traps: 0,
            category: if bot { event.client.category } else { None },
            rule: if bot {
                None
            } else {
                event.site.rule.as_deref()
            },
        });
        group.requests += 1;
        group.denied += usize::from(event.denied);
        group.traps += usize::from(event.trap.is_some());
    }

    fn top(groups: HashMap<&'a str, Self>) -> Vec<Self> {
        let mut rows: Vec<_> = groups.into_values().collect();
        rows.sort_unstable_by_key(|row| (std::cmp::Reverse(row.requests), row.name));
        rows.truncate(64);
        rows
    }
}

pub(in crate::http) async fn activity(
    State(app): State<App>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    Query(mut filters): Query<Filters>,
) -> Result<Json<Value>> {
    let limit = filters.limit.unwrap_or(60);
    if !(1..=200).contains(&limit) || filters.q.chars().count() > 128 {
        return Err(ApiError::bad(
            "Проверьте длину фильтра и размер страницы (1–200).",
        ));
    }
    if let Some(value) = filters.site {
        filters.site =
            Some(super::domain(&value).ok_or_else(|| ApiError::bad("Проверьте домен."))?);
    }
    if filters
        .bot
        .as_ref()
        .is_some_and(|s| s.is_empty() || s.len() > 64)
    {
        return Err(ApiError::bad("Проверьте название бота."));
    }
    filters.q = filters.q.trim().to_lowercase();
    let now = Instant::now();
    let current = remote.ip().to_canonical();
    let mode = app.filter.active.read().config.protection.journal;
    let bans = app.filter.defense.lock().list(now);
    let events: Vec<_> = {
        let mut log = app.filter.log.lock();
        log.expire(now);
        log.events.iter().rev().cloned().collect()
    };

    let mut visitors = HashMap::new();
    let mut sites = HashMap::new();
    let mut agents = HashMap::new();
    let mut denied = 0;
    let mut bots = 0;
    let mut traps = 0;
    let mut streams = 0;
    let mut errors = 0;
    let mut page = Vec::new();
    let mut more = false;
    for event in &events {
        let is_bot = usize::from(event.client.is_bot());
        let is_trap = usize::from(event.trap.is_some());
        denied += usize::from(event.denied);
        bots += is_bot;
        traps += is_trap;
        streams += usize::from(playback(&event.route));
        errors += usize::from(event.status >= 400 && !event.denied);
        if let Some(ip) = event.ip {
            let client = visitors.entry(ip).or_insert_with(|| Visitor {
                ip,
                latest: event.time,
                client: event.client,
                account: event.account.clone(),
                host: event.site.host.clone(),
                requests: 0,
                denied: 0,
                traps: 0,
                bots: 0,
                can_ban: can_ban(ip, current),
            });
            client.requests += 1;
            client.denied += usize::from(event.denied);
            client.bots += is_bot;
            client.traps += is_trap;
        }
        if let Some(name) = event.site.host.as_deref() {
            Group::observe(&mut sites, event, name, false);
        }
        if event.client.is_bot() {
            Group::observe(&mut agents, event, event.client.name, true);
        }
        if !more && filters.matches(event) {
            if page.len() == limit {
                more = true;
            } else {
                page.push(event);
            }
        }
    }
    let mut visitors: Vec<_> = visitors.into_values().collect();
    visitors.sort_unstable_by_key(|row| (std::cmp::Reverse(row.requests), row.ip));
    let clients = visitors.len();
    visitors.truncate(64);
    let blocked_ips: HashSet<_> = bans.iter().map(|ban| ban.ip).collect();
    for row in &mut visitors {
        row.can_ban &= !blocked_ips.contains(&row.ip);
    }
    Ok(Json(json!({
        "mode": mode,
        "capacity": CAPACITY,
        "retention_seconds": RETENTION.as_secs(),
        "current_ip": current,
        "counts": {
            "total": events.len(),
            "denied": denied,
            "bots": bots,
            "traps": traps,
            "playback": streams,
            "errors": errors,
            "clients": clients,
            "sites": sites.len(),
            "agents": agents.len(),
        },
        "sites": Group::top(sites),
        "agents": Group::top(agents),
        "bans": bans,
        "clients": visitors,
        "events": page,
        "more": more,
    })))
}

fn can_ban(ip: IpAddr, remote: IpAddr) -> bool {
    ip != remote && !ip.is_loopback() && !ip.is_unspecified() && !ip.is_multicast()
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
enum Command {
    Clear {},
    Ban { ip: IpAddr, minutes: u16 },
    Unban { ip: IpAddr },
}

pub(in crate::http) async fn control(
    State(app): State<App>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    Extension(action): Extension<Action>,
    body: Bytes,
) -> Result<Json<Value>> {
    app.writable()?;
    match decode(&body)? {
        Command::Clear {} => {
            action.record("clear");
            app.filter.log.lock().events.clear();
        }
        Command::Ban { ip, minutes } => {
            let ip = ip.to_canonical();
            action.block(ip, Some(minutes));
            if !can_ban(ip, remote.ip().to_canonical()) || !(1..=1440).contains(&minutes) {
                return Err(ApiError::bad(
                    "Нужен другой удалённый IP и срок от 1 до 1440 минут.",
                ));
            }
            if !app
                .filter
                .defense
                .lock()
                .ban(ip, "manual", minutes, Instant::now())
            {
                return Err(ApiError(
                    StatusCode::CONFLICT,
                    "Достигнут лимит временных блокировок.".into(),
                ));
            }
        }
        Command::Unban { ip } => {
            let ip = ip.to_canonical();
            action.block(ip, None);
            app.filter.defense.lock().unban(ip);
        }
    }
    Ok(Json(json!({"ok": true})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        http::waf::{Filter, Trace},
        store::Store,
    };
    use axum::{body::Body, extract::Request};

    #[test]
    fn memory_limit_expiration_and_cancelled_requests() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), false)?;
        let args = crate::config::Args::local(0, dir.path())?;
        let filter = Filter::new(&store, &args)?;
        let ip = Some("127.0.0.1".parse()?);
        let mut request = Request::new(Body::empty());

        for _ in 0..=CAPACITY {
            let (trace, denied) = Trace::begin(&filter, &mut request, ip);
            assert!(denied.is_none());
            trace.finish(StatusCode::OK);
        }
        let (cancelled, _) = Trace::begin(&filter, &mut request, ip);
        drop(cancelled);
        let (trace, _) = Trace::begin(&filter, &mut request, ip);
        trace.finish(StatusCode::FORBIDDEN);

        let mut journal = filter.log.lock();
        assert_eq!(journal.events.len(), CAPACITY);
        assert_eq!(journal.events[0].id, 4);
        journal.configure(Mode::Security);
        assert_eq!(journal.events.len(), 2);
        assert_eq!(journal.events[0].status, 499);
        assert_eq!(journal.events[0].reason, "cancelled");
        assert!(journal.events[1].denied);
        let latest = journal.events[1].completed;
        journal.expire(latest + RETENTION);
        assert!(journal.events.is_empty());
        drop(journal);

        let (trace, _) = Trace::begin(&filter, &mut request, ip);
        trace.finish(StatusCode::OK);
        let mut journal = filter.log.lock();
        assert_eq!(journal.events[0].id, CAPACITY as u64 + 4);
        journal.configure(Mode::Off);
        assert!(journal.events.is_empty());
        Ok(())
    }
}
