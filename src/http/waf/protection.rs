use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    net::IpAddr,
    time::{Duration, Instant},
};

use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};

use super::{
    ApiError, Result,
    agents::{self, Category},
    rules,
};

pub(super) const TRAPS: &[&str] = &[
    "/.env",
    "/.git",
    "/.aws/credentials",
    "/wp-login.php",
    "/wp-admin",
    "/xmlrpc.php",
    "/phpmyadmin",
    "/phpinfo.php",
    "/server-status",
    "/actuator/env",
    "/config.php",
    "/vendor/phpunit",
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Mode {
    #[default]
    All,
    Security,
    Off,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Protection {
    pub journal: Mode,
    pub robots_disallow: bool,
    pub traps: bool,
    pub extra_traps: String,
    pub trap_threshold: u16,
    pub auth_threshold: u16,
    pub ban_minutes: u16,
    pub rate_limit: u16,
    pub bot_categories: Vec<Category>,
    pub deny_agents: String,
    pub allow_agents: String,
}

impl Default for Protection {
    fn default() -> Self {
        Self {
            journal: Mode::All,
            robots_disallow: true,
            traps: true,
            extra_traps: String::new(),
            trap_threshold: 3,
            auth_threshold: 10,
            ban_minutes: 15,
            rate_limit: 30,
            bot_categories: vec![Category::Scanners],
            deny_agents: String::new(),
            allow_agents: String::new(),
        }
    }
}

impl Protection {
    pub fn validate(&self) -> Result<()> {
        if self.trap_threshold > 100 || self.auth_threshold > 100 {
            return Err(ApiError::bad("Порог срабатывания должен быть от 0 до 100."));
        }
        if !(1..=1440).contains(&self.ban_minutes) || self.rate_limit > 1000 {
            return Err(ApiError::bad(
                "Проверьте время блокировки (1–1440 мин) и лимит запросов (0–1000).",
            ));
        }
        if self.bot_categories.len() > 9
            || self
                .bot_categories
                .iter()
                .enumerate()
                .any(|(i, item)| self.bot_categories[..i].contains(item))
        {
            return Err(ApiError::bad("Проверьте категории ботов."));
        }
        agents::validate(&self.allow_agents)?;
        agents::validate(&self.deny_agents)?;
        for (index, (line, value)) in rules(&self.extra_traps).enumerate() {
            if index >= 64
                || value.len() > 120
                || !value.starts_with('/')
                || value
                    .split('/')
                    .skip(1)
                    .any(|s| s.is_empty() || matches!(s, "." | ".."))
                || !value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/_-.".contains(&b))
            {
                return Err(ApiError::bad(format!(
                    "Проверьте путь ловушки, строка {line}."
                )));
            }
        }
        Ok(())
    }
}

pub(super) fn trap_set(extra: &str) -> HashSet<String> {
    TRAPS
        .iter()
        .map(|s| s.to_string())
        .chain(rules(extra).map(|(_, value)| value.to_ascii_lowercase()))
        .collect()
}

// Only inspect unmatched routes. A movie called .env.mp4, for example,
// is legitimate on a media route. Never pass the normalized path to Axum.
pub(super) fn trap_match<'a>(paths: &'a HashSet<String>, raw: &str) -> Option<&'a str> {
    if raw.len() > 4096 {
        return None;
    }
    let mut decoded = Cow::Borrowed(raw);
    for _ in 0..2 {
        if !decoded.contains('%') {
            break;
        }
        decoded = Cow::Owned(
            percent_decode_str(&decoded)
                .decode_utf8_lossy()
                .into_owned(),
        );
    }
    let mut path = String::new();
    for piece in decoded.split(['/', '\\']) {
        match piece {
            "" | "." => continue,
            ".." => {
                path.truncate(path.rfind('/').unwrap_or(0));
                continue;
            }
            _ => {}
        }
        path.push('/');
        path.push_str(&piece.to_ascii_lowercase());
        if let Some(hit) = paths.get(&path) {
            return Some(hit);
        }
    }
    None
}

const MAX_CLIENTS: usize = 4096;
const MAX_BANS: usize = 256;
const WINDOW: Duration = Duration::from_secs(60);
const TOKEN: u64 = 1_000_000_000;

#[derive(Default)]
struct Attempts {
    since: Option<Instant>,
    count: u16,
}

impl Attempts {
    fn hit(&mut self, now: Instant, threshold: u16) -> bool {
        if threshold == 0 {
            return false;
        }
        if self
            .since
            .is_none_or(|since| now.saturating_duration_since(since) >= WINDOW)
        {
            self.since = Some(now);
            self.count = 0;
        }
        self.count = self.count.saturating_add(1);
        self.count >= threshold
    }
}

struct Meter {
    last: Instant,
    tokens_nano: u64,
    traps: Attempts,
    failures: Attempts,
}

impl Meter {
    fn new(now: Instant) -> Self {
        Self {
            last: now,
            tokens_nano: u64::MAX,
            traps: Attempts::default(),
            failures: Attempts::default(),
        }
    }

    fn accepts(&mut self, now: Instant, rate: u16) -> bool {
        let elapsed = now
            .saturating_duration_since(self.last)
            .min(Duration::from_secs(2))
            .as_nanos() as u64;
        let rate = u64::from(rate);
        self.last = self.last.max(now);
        // Keep a two-second burst for apps that fetch the playlist, history
        // and torrent state together. Fractions survive successive requests.
        self.tokens_nano = self
            .tokens_nano
            .saturating_add(elapsed * rate)
            .min(2 * TOKEN * rate);
        if self.tokens_nano < TOKEN {
            return false;
        }
        self.tokens_nano -= TOKEN;
        true
    }
}

#[derive(Clone, Copy, Serialize)]
pub(super) struct Ban {
    pub ip: IpAddr,
    pub reason: &'static str,
    pub remaining: u64,
}

struct Until {
    expiry: Instant,
    reason: &'static str,
}

#[derive(Default)]
pub(super) struct Defense {
    clients: HashMap<IpAddr, Meter>,
    bans: HashMap<IpAddr, Until>,
}

impl Defense {
    pub fn maintain(&mut self, now: Instant) {
        self.clients
            .retain(|_, entry| now.saturating_duration_since(entry.last) < WINDOW);
        self.bans.retain(|_, entry| entry.expiry > now);
    }

    pub fn reset_meters(&mut self) {
        self.clients.clear();
    }

    pub fn list(&self, now: Instant) -> Vec<Ban> {
        let mut rows: Vec<_> = self
            .bans
            .keys()
            .filter_map(|&ip| self.banned(ip, now))
            .collect();
        rows.sort_by_key(|row| row.ip);
        rows
    }

    pub fn banned(&self, ip: IpAddr, now: Instant) -> Option<Ban> {
        let ban = self.bans.get(&ip)?;
        (ban.expiry > now).then(|| Ban {
            ip,
            reason: ban.reason,
            remaining: (ban.expiry.saturating_duration_since(now).as_millis() as u64)
                .div_ceil(1000)
                .max(1),
        })
    }

    pub fn unban(&mut self, ip: IpAddr) {
        self.bans.remove(&ip);
        self.clients.remove(&ip);
    }

    pub fn ban(&mut self, ip: IpAddr, reason: &'static str, minutes: u16, now: Instant) -> bool {
        if ip.is_loopback()
            || ip.is_unspecified()
            || ip.is_multicast()
            || !(1..=1440).contains(&minutes)
        {
            return false;
        }
        if self.bans.len() >= MAX_BANS && !self.bans.contains_key(&ip) {
            self.bans.retain(|_, entry| entry.expiry > now);
            if self.bans.len() >= MAX_BANS {
                return false;
            }
        }
        let expiry = now + Duration::from_secs(u64::from(minutes) * 60);
        self.bans.insert(ip, Until { expiry, reason });
        self.clients.remove(&ip);
        true
    }

    // Meters are separate from active bans. A flood of new addresses
    // cannot evict an existing ban or make the table grow without bound.
    fn meter(&mut self, ip: IpAddr, now: Instant) -> &mut Meter {
        if self.clients.len() >= MAX_CLIENTS && !self.clients.contains_key(&ip) {
            // Evict the coldest eighth in one pass so new peers are not all
            // rejected for a minute and we don't scan the table on every miss.
            let mut ages: Vec<_> = self.clients.iter().map(|(&ip, m)| (m.last, ip)).collect();
            let (oldest, _, _) = ages.select_nth_unstable(MAX_CLIENTS / 8);
            for &(_, addr) in oldest.iter() {
                self.clients.remove(&addr);
            }
        }
        self.clients.entry(ip).or_insert_with(|| Meter::new(now))
    }

    pub fn exceeds_rate(&mut self, ip: IpAddr, rate: u16, now: Instant) -> bool {
        if rate == 0 || ip.is_loopback() {
            return false;
        }
        !self.meter(ip, now).accepts(now, rate)
    }

    pub fn strike(
        &mut self,
        ip: IpAddr,
        rule: &'static str,
        policy: &Protection,
        now: Instant,
    ) -> bool {
        if ip.is_loopback() || self.banned(ip, now).is_some() {
            return false;
        }
        let meter = self.meter(ip, now);
        meter.last = meter.last.max(now);
        let hit = match rule {
            "trap" => meter.traps.hit(now, policy.trap_threshold),
            "credentials" => meter.failures.hit(now, policy.auth_threshold),
            _ => false,
        };
        hit && self.ban(ip, rule, policy.ban_minutes, now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sentinel_path_boundaries_and_encoding() {
        let traps = trap_set("/private/backup");
        for raw in [
            "/.ENV",
            "/%252egit/HEAD",
            "//./.git/config",
            "/p/../.env",
            "/wp-admin/abc",
            "/.git%5cconfig",
            "/private/Backup",
        ] {
            assert!(trap_match(&traps, raw).is_some(), "{raw}");
        }
        for raw in [
            "/.environment",
            "/other/wp-admin",
            "/private/backup2",
            "/play/film/.env",
        ] {
            assert!(trap_match(&traps, raw).is_none(), "{raw}");
        }
    }

    #[test]
    fn short_intervals_refill_and_large_intervals_are_capped() {
        let start = Instant::now();
        let mut meter = Meter::new(start);
        assert!(meter.accepts(start, 1));
        assert!(meter.accepts(start, 1));
        for n in 1..10_000 {
            assert!(!meter.accepts(start + Duration::from_micros(n * 100), 1));
        }
        assert!(meter.accepts(start + Duration::from_secs(1), 1));
        let later = start + Duration::from_secs(500);
        assert!(meter.accepts(later, 1));
        assert!(meter.accepts(later, 1));
        assert!(!meter.accepts(later, 1));
    }

    #[test]
    fn full_client_table_keeps_active_meters_and_bans_but_admits_new_peers() {
        use std::net::Ipv4Addr;

        let mut guard = Defense::default();
        let now = Instant::now();
        let addr = |n: usize| IpAddr::V4(Ipv4Addr::from(0x0a00_0001 + n as u32));
        let banned = addr(MAX_CLIENTS + 1);
        assert!(guard.ban(banned, "manual", 5, now));
        for i in 0..MAX_CLIENTS {
            assert!(!guard.exceeds_rate(addr(i), 1, now));
        }
        let next = now + Duration::from_millis(100);
        assert!(!guard.exceeds_rate(addr(0), 1, next));
        assert!(!guard.exceeds_rate(addr(MAX_CLIENTS), 1, next));
        assert!(guard.exceeds_rate(addr(0), 1, next));
        assert!(guard.clients.len() <= MAX_CLIENTS);
        assert!(guard.banned(banned, next).is_some());
        for i in 1..MAX_BANS {
            assert!(guard.ban(addr(i), "manual", 1, now));
        }
        assert!(!guard.ban(addr(MAX_BANS), "manual", 1, next));
        assert!(guard.ban(addr(MAX_BANS), "manual", 1, next + WINDOW));
        assert!(guard.banned(banned, next + WINDOW).is_some());
    }

    #[test]
    fn independent_buckets_windows_and_expiration() {
        let policy = Protection {
            auth_threshold: 2,
            ban_minutes: 1,
            ..Protection::default()
        };
        let mut guard = Defense::default();
        let now = Instant::now();
        let one = "192.0.2.1".parse().unwrap();
        let two = "192.0.2.2".parse().unwrap();
        let local = "::1".parse().unwrap();
        for _ in 0..4 {
            assert!(!guard.exceeds_rate(one, 2, now));
        }
        assert!(guard.exceeds_rate(one, 2, now));
        assert!(!guard.exceeds_rate(two, 2, now));
        assert!(!guard.exceeds_rate(one, 2, now + Duration::from_millis(500)));
        assert!(!guard.strike(two, "trap", &policy, now));
        assert!(!guard.strike(two, "credentials", &policy, now));
        let next = now + WINDOW;
        assert!(!guard.strike(two, "credentials", &policy, next));
        assert!(guard.strike(two, "credentials", &policy, next));
        assert_eq!(guard.banned(two, next).unwrap().remaining, 60);
        assert!(guard.banned(one, next).is_none());
        assert!(guard.banned(two, next + WINDOW).is_none());
        for _ in 0..100 {
            assert!(!guard.strike(local, "trap", &policy, now));
            assert!(!guard.exceeds_rate(local, 1, now));
        }
        guard.maintain(next + WINDOW);
        assert!(guard.clients.is_empty() && guard.bans.is_empty());
    }
}
