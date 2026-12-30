mod activity;
mod agents;
mod protection;
mod request;

use std::{collections::HashSet, net::IpAddr, sync::Arc, time::Instant};

use axum::{
    Extension, Json,
    body::Bytes,
    extract::{Query, State},
    http::HeaderMap,
};
use ipnet::IpNet;
use parking_lot::{Mutex as ShortLock, RwLock};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use url::Url;

use agents::Signatures;
use protection::{Defense, Protection, TRAPS};

pub(super) use activity::{activity, control};
pub(super) use request::{Action, Trace};

use super::{ApiError, App, Result, decode, security::sessions::Client as RequestClient};
use crate::{
    config::{Args, parse_player_origin},
    store::Store,
};

// These site rules apply before custom origins and IP allowlists. Shared
// hosting zones must only be listed at the individual tenant's hostname.
const DEFAULT_DENY: &[&str] = &[
    "abhq.ru",
    "abmsx.tech",
    "akter.black",
    "beta.l-vid.online",
    "cinema.msxplayer.ru",
    "diskstation.me",
    "kinohub.uk",
    "krilzov.it",
    "lampa-alex.ru",
    "lampa.click",
    "lampa.land",
    "lampa.run",
    "lampa.stream",
    "lampa1.ru",
    "lampaua.mooo.com",
    "line.pm",
    "lmp.pp.ua",
    "my.lampa.qzz.io",
    "myds.me",
    "ndst.pw",
    "netcraft.com",
    "nnmtv.pw",
    "siaivo.github.io",
    "siaivo.isroot.in",
    "siaivo.tv",
    "tvigl.info",
    "uspeh.my",
    "uspeh.sbs",
    "usph.xyz",
    "xabb.ru",
    "zoominfo.com",
    "zorya-tv.duckdns.org",
    "zorya-tv.pages.dev",
];

#[derive(Default, Deserialize, Serialize)]
struct Lists {
    whitelist: String,
    blacklist: String,
    referers: String,
}

#[derive(Default, Serialize)]
struct Configuration {
    #[serde(flatten)]
    lists: Lists,
    player_origins: String,
    allow_all_players: bool,
    strict_playback: bool,
    protection: Protection,
}

#[derive(Default, Deserialize)]
struct Change {
    #[serde(flatten)]
    lists: Lists,
    player_origins: Option<String>,
    allow_all_players: Option<bool>,
    strict_playback: Option<bool>,
    protection: Option<Protection>,
}

impl Change {
    // Older clients send only the three original lists. Preserve the owner's
    // mode and sites unless the request actually supplies new player rules.
    fn merge(self, previous: &Configuration) -> Configuration {
        let allow_all_players = self.allow_all_players.unwrap_or_else(|| {
            previous.allow_all_players
                && self
                    .player_origins
                    .as_deref()
                    .is_none_or(|text| rules(text).next().is_none())
        });
        Configuration {
            lists: self.lists,
            player_origins: self
                .player_origins
                .unwrap_or_else(|| previous.player_origins.clone()),
            allow_all_players,
            strict_playback: self.strict_playback.unwrap_or(previous.strict_playback),
            protection: self
                .protection
                .unwrap_or_else(|| previous.protection.clone()),
        }
    }
}

#[derive(Serialize)]
struct Warning {
    list: &'static str,
    line: usize,
    code: &'static str,
}

#[derive(Serialize)]
pub struct Snapshot {
    #[serde(flatten)]
    config: Configuration,
    startup_player_origins: Vec<String>,
    builtin_domains: &'static [&'static str],
    builtin_traps: &'static [&'static str],
    #[serde(skip)]
    signatures: Signatures,
    #[serde(skip)]
    traps: HashSet<String>,
    warnings: Vec<Warning>,
    read_only: bool,
    ip_enabled: bool,
    referer_enabled: bool,
    #[serde(skip)]
    allowed: Ranges,
    #[serde(skip)]
    denied: Ranges,
    #[serde(skip)]
    domains: HashSet<String>,
    #[serde(skip)]
    players: HashSet<String>,
}

struct Ranges(Vec<(IpAddr, IpAddr)>);

impl Ranges {
    fn parse(name: &'static str, text: &str, warnings: &mut Vec<Warning>) -> Self {
        let mut ranges = Vec::new();
        for (line, value) in rules(text) {
            let rule = range(value).or_else(|| {
                let (description, spec) = value.split_once(':')?;
                if description.trim().is_empty() {
                    return None;
                }
                range(spec.trim())
            });
            match rule {
                Some(range) => ranges.push(range),
                None => warnings.push(Warning {
                    list: name,
                    line,
                    code: "invalid_ip_range",
                }),
            }
        }
        ranges.sort_unstable();
        let mut merged: Vec<(IpAddr, IpAddr)> = Vec::new();
        for (first, last) in ranges {
            if let Some((_, end)) = merged.last_mut()
                && *end >= first
            {
                *end = last.max(*end);
            } else {
                merged.push((first, last));
            }
        }
        Self(merged)
    }

    fn contains(&self, ip: IpAddr) -> bool {
        let index = self.0.partition_point(|(start, _)| *start <= ip);
        index > 0 && self.0[index - 1].1 >= ip
    }

    fn empty(&self) -> bool {
        self.0.is_empty()
    }
}

fn rules(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.lines().enumerate().filter_map(|(i, line)| {
        let rule = line.trim();
        (!rule.is_empty() && !rule.starts_with('#')).then_some((i + 1, rule))
    })
}

fn range(text: &str) -> Option<(IpAddr, IpAddr)> {
    let (a, b) = if text.contains('/') {
        let block = text.parse::<IpNet>().ok()?;
        (block.network(), block.broadcast())
    } else if let Some((a, b)) = text.split_once('-') {
        (a.trim().parse().ok()?, b.trim().parse().ok()?)
    } else {
        let ip = text.parse().ok()?;
        (ip, ip)
    };
    let (a, b) = (a.to_canonical(), b.to_canonical());
    (a.is_ipv4() == b.is_ipv4() && a <= b).then_some((a, b))
}

fn domain(text: &str) -> Option<String> {
    if let Ok(ip) = text.parse::<IpAddr>() {
        return Some(ip.to_string());
    }
    let url = if text.contains("://") {
        Url::parse(text).ok()?
    } else {
        Url::parse(&format!("http://{text}")).ok()?
    };
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return None;
    }
    let name = url
        .host_str()?
        .trim_end_matches('.')
        .trim_matches(['[', ']']);
    if let Ok(ip) = name.parse::<IpAddr>() {
        return Some(ip.to_string());
    }
    let valid = name.len() <= 253
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        });
    valid.then(|| name.to_owned())
}

fn add_player_rule(
    players: &mut HashSet<String>,
    rule: &str,
) -> std::result::Result<(), &'static str> {
    if rule.contains("://") {
        players.insert(parse_player_origin(rule)?);
    } else {
        if rule.eq_ignore_ascii_case("null") || domain(rule).is_none() {
            return Err("invalid player domain");
        }
        let http = parse_player_origin(&format!("http://{rule}"))?;
        let https = parse_player_origin(&format!("https://{rule}"))?;
        players.extend([http, https]);
    }
    Ok(())
}

impl Snapshot {
    fn parse(config: Configuration, args: &Args) -> Self {
        let lists = &config.lists;
        let mut warnings = Vec::new();
        let allowed = Ranges::parse("whitelist", &lists.whitelist, &mut warnings);
        let denied = Ranges::parse("blacklist", &lists.blacklist, &mut warnings);
        let mut domains: HashSet<String> =
            DEFAULT_DENY.iter().map(|name| name.to_string()).collect();
        for (line, rule) in rules(&lists.referers) {
            if let Some(name) = domain(rule) {
                domains.insert(name);
            } else {
                warnings.push(Warning {
                    list: "referers",
                    line,
                    code: "invalid_referer",
                });
            }
        }
        let mut players = args.player_origins.iter().cloned().collect();
        for (line, rule) in rules(&config.player_origins) {
            if add_player_rule(&mut players, rule).is_err() {
                warnings.push(Warning {
                    list: "player_origins",
                    line,
                    code: "invalid_player_origin",
                });
            }
        }
        let policy = &config.protection;
        Self {
            players,
            startup_player_origins: args.player_origins.clone(),
            builtin_domains: DEFAULT_DENY,
            builtin_traps: TRAPS,
            signatures: Signatures::new(&policy.allow_agents, &policy.deny_agents),
            traps: protection::trap_set(&policy.extra_traps),
            config,
            warnings,
            read_only: args.rdb,
            ip_enabled: !allowed.empty() || !denied.empty(),
            referer_enabled: !domains.is_empty(),
            allowed,
            denied,
            domains,
        }
    }

    fn matched_domain<'a>(&'a self, mut host: &str) -> Option<&'a str> {
        if host.parse::<IpAddr>().is_ok() {
            return self.domains.get(host).map(String::as_str);
        }
        let mut matched = None;
        loop {
            if let Some(rule) = self.domains.get(host) {
                if DEFAULT_DENY.binary_search(&rule.as_str()).is_ok() {
                    return Some(rule);
                }
                matched.get_or_insert(rule.as_str());
            }
            let Some((_, base)) = host.split_once('.') else {
                return matched;
            };
            host = base;
        }
    }

    fn ip_denial(&self, ip: Option<IpAddr>) -> Option<&'static str> {
        if !self.ip_enabled {
            return None;
        }
        let Some(ip) = ip else {
            return Some("missing_ip");
        };
        if self.denied.contains(ip) {
            Some("ip_blacklist")
        } else if !self.allowed.empty() && !self.allowed.contains(ip) {
            Some("ip_allowlist")
        } else {
            None
        }
    }

    fn site(&self, headers: &HeaderMap) -> Site {
        let mut site = Site::default();
        for key in ["origin", "x-lampa-origin", "referer"] {
            for value in headers.get_all(key) {
                let Some(host) = std::str::from_utf8(value.as_bytes())
                    .ok()
                    .and_then(source_host)
                else {
                    continue;
                };
                if let Some(rule) = self.matched_domain(&host) {
                    return Site {
                        host: Some(host),
                        header: Some(key),
                        rule: Some(rule.to_owned()),
                    };
                }
                if site.host.is_none() {
                    site.host = Some(host);
                    site.header = Some(key);
                }
            }
        }
        site
    }

    fn permits(&self, ip: Option<IpAddr>, headers: &HeaderMap) -> bool {
        self.ip_denial(ip).is_none()
            && self.site(headers).rule.is_none()
            && self
                .signatures
                .inspect(headers, &self.config.protection.bot_categories)
                .1
                .is_none()
    }
}

#[derive(Default, Serialize)]
struct Site {
    host: Option<String>,
    header: Option<&'static str>,
    rule: Option<String>,
}

fn source_host(raw: &str) -> Option<String> {
    let source = raw.trim();
    if source.is_empty() || source == "null" {
        return None;
    }
    // Some native clients supply just a hostname or a scheme-relative URL.
    // Always retain only the canonical host, never credentials, path or query.
    let explicit_scheme = source
        .split_once("://")
        .is_some_and(|(scheme, _)| !scheme.contains(['/', '?', '#']));
    let url = if explicit_scheme {
        Url::parse(source).ok()?
    } else {
        let bare = source.strip_prefix("//").unwrap_or(source);
        if bare.starts_with('/') {
            return None;
        }
        Url::parse(&format!("http://{bare}")).ok()?
    };
    domain(url.host_str()?)
}

pub struct Filter {
    active: RwLock<Arc<Snapshot>>,
    edit: Mutex<()>,
    defense: ShortLock<Defense>,
    log: ShortLock<activity::Journal>,
}

impl Filter {
    pub fn new(store: &Store, args: &Args) -> anyhow::Result<Self> {
        // A pre-existing operator list still restricts access after upgrading.
        let saved: Change = store.load("waf")?;
        let config = saved.merge(&Configuration {
            allow_all_players: args.lan_guests.is_none()
                && args.player_origins.is_empty()
                && args.origin.is_empty(),
            ..Configuration::default()
        });
        config
            .protection
            .validate()
            .map_err(|error| anyhow::anyhow!(error.1))?;
        Ok(Self {
            active: RwLock::new(Arc::new(Snapshot::parse(config, args))),
            edit: Mutex::new(()),
            defense: ShortLock::default(),
            log: ShortLock::default(),
        })
    }

    pub(super) fn player_origin(&self, origin: &str) -> bool {
        let active = self.active.read();
        active.players.contains(origin)
            || (active.config.allow_all_players
                && parse_player_origin(origin).is_ok_and(|normalized| normalized == origin))
    }

    pub(super) fn player_policy(&self) -> (bool, bool) {
        let active = self.active.read();
        (active.config.allow_all_players, !active.players.is_empty())
    }

    pub(super) fn strict_playback(&self) -> bool {
        self.active.read().config.strict_playback
    }

    pub(super) fn maintain(&self) {
        let now = Instant::now();
        self.defense.lock().maintain(now);
        self.log.lock().expire(now);
    }
}

pub async fn reset(store: &Store) -> anyhow::Result<()> {
    store.save("waf", &Lists::default()).await
}

pub async fn robots(State(app): State<App>) -> axum::response::Response {
    use axum::{http::StatusCode, response::IntoResponse};

    if app.filter.active.read().config.protection.robots_disallow {
        super::web::asset("text/plain; charset=utf-8", b"User-agent: *\nDisallow: /\n")
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

pub async fn get(State(app): State<App>) -> Json<Arc<Snapshot>> {
    Json(app.filter.active.read().clone())
}

#[derive(Deserialize)]
pub struct Options {
    #[serde(default)]
    checked: bool,
}

// Use the same address the security guard resolved for the journal and access rules.
fn current_ip(client: RequestClient) -> Result<IpAddr> {
    client
        .ip
        .ok_or_else(|| ApiError::bad("Не удалось определить IP-адрес клиента."))
}

pub(super) async fn update(
    State(app): State<App>,
    Extension(client): Extension<RequestClient>,
    Query(options): Query<Options>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Arc<Snapshot>>> {
    app.writable()?;
    let change: Change = decode(&body)?;
    let _edit = app.filter.edit.lock().await;
    let config = change.merge(&app.filter.active.read().config);
    config.protection.validate()?;
    let next = Arc::new(Snapshot::parse(config, &app.library.args));
    // The panel opts in to strict validation. Older clients expect successful
    // saves with warnings for unknown entries in imported filter lists.
    if options.checked {
        if let Some(warning) = next.warnings.first() {
            let name = match warning.list {
                "whitelist" => "Разрешённые IP",
                "blacklist" => "Запрещённые IP",
                "player_origins" => "Разрешённые сайты",
                _ => "Запрещённые домены",
            };
            return Err(ApiError::bad(format!(
                "Проверьте список «{name}», строка {}.",
                warning.line
            )));
        }
        let ip = current_ip(client)?;
        if !next.permits(Some(ip), &headers) {
            return Err(ApiError::bad(format!(
                "Правила закроют доступ к панели с вашего адреса {ip}. Проверьте IP, домены и правила User-Agent."
            )));
        }
    }
    app.library.store.save("waf", &next.config).await?;
    let mut active = app.filter.active.write();
    app.filter.defense.lock().reset_meters();
    app.filter
        .log
        .lock()
        .configure(next.config.protection.journal);
    *active = next.clone();
    if next.config.strict_playback {
        app.security.clear_handoffs();
    }
    Ok(Json(next))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_is_the_host_even_when_a_path_or_query_contains_another_url() {
        for raw in [
            "SIAIVO.TV./watch?next=https://other.example",
            "//siaivo.tv:8080/https://other.example/",
            "https://name:password@siaivo.tv:443/?token=value",
            "siaivo.tv/path#https://other.example/",
        ] {
            assert_eq!(source_host(raw).as_deref(), Some("siaivo.tv"));
        }
        assert_eq!(
            source_host("пример.рф").as_deref(),
            Some("xn--e1afmkfd.xn--p1ai")
        );
        for raw in ["null", "", "/a?next=https://other.example", "/foo"] {
            assert!(source_host(raw).is_none());
        }
    }

    #[test]
    fn addresses_and_header_hosts_are_independent() {
        let snapshot = Snapshot::parse(
            Configuration {
                lists: Lists {
                    whitelist: "home: 192.168.10.0/24\n192.168.10.240-192.168.11.3\n::1\n# test"
                        .into(),
                    blacklist: "192.168.10.2-192.168.10.7\nbad-ip".into(),
                    referers: "https://пример.рф:7777/\nexample.org\n*.invalid".into(),
                },
                ..Configuration::default()
            },
            &Args::local(0, std::path::Path::new("/")).unwrap(),
        );
        assert_eq!(snapshot.warnings.len(), 2);
        let mut headers = HeaderMap::new();
        let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap());
        assert!(snapshot.permits(ip("192.168.11.2"), &headers));
        assert!(snapshot.permits(ip("::1"), &headers));
        assert!(!snapshot.permits(ip("192.168.10.3"), &headers));
        assert!(!snapshot.permits(ip("192.168.11.4"), &headers));
        headers.insert("referer", "http://notexample.org/".parse().unwrap());
        assert!(snapshot.permits(ip("::1"), &headers));
        headers.insert("x-lampa-origin", "http://tv.example.org/".parse().unwrap());
        assert!(!snapshot.permits(ip("::1"), &headers));
        assert!(snapshot.matched_domain("xn--e1afmkfd.xn--p1ai").is_some());
        assert!(!snapshot.permits(None, &headers));
    }
}
