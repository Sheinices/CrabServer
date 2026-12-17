use std::{
    collections::HashSet, fs::File, io::Read, net::IpAddr, path::Path, sync::Arc, time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use parking_lot::RwLock;
use reqwest::header::LOCATION;
use tokio::{
    sync::watch,
    time::{sleep, timeout},
};
use url::{Host, Url};

use super::Engine;
use crate::{
    config::{Args, Settings},
    links::{get_url, is_public, read_bounded},
};

const MAX_LIST: usize = 64 * 1024;
const MAX_TRACKERS: usize = 64;
const REFRESH: Duration = Duration::from_secs(12 * 60 * 60);
const MIRRORS: [&str; 4] = [
    "https://raw.githubusercontent.com/ngosang/trackerslist/master/trackers_best_ip.txt",
    "https://ngosang.github.io/trackerslist/trackers_best_ip.txt",
    "https://cdn.jsdelivr.net/gh/ngosang/trackerslist@master/trackers_best_ip.txt",
    "https://raw.githack.com/ngosang/trackerslist/master/trackers_best_ip.txt",
];

#[derive(Default, Clone, PartialEq, Eq)]
struct Sources {
    custom: String,
    mirrors: bool,
}

impl Sources {
    fn from_settings(settings: &Settings) -> Self {
        if !matches!(settings.retrackers_mode, 1 | 3) {
            return Self::default();
        }
        Self {
            custom: settings.trackers_list_url.trim().to_owned(),
            mirrors: settings.use_tracker_mirrors,
        }
    }

    fn enabled(&self) -> bool {
        !self.custom.is_empty() || self.mirrors
    }

    fn candidates(&self, allow_local: bool) -> Vec<(&str, bool)> {
        let mut urls = Vec::new();
        if !self.custom.is_empty() {
            urls.push((self.custom.as_str(), allow_local));
        }
        if self.mirrors {
            // Only the administrator's own URL may opt into LAN access.
            for mirror in MIRRORS {
                if mirror != self.custom {
                    urls.push((mirror, false));
                }
            }
        }
        urls
    }
}

async fn first_available(sources: &[(&str, bool)]) -> Result<Vec<String>> {
    for &(url, allow_local) in sources {
        let request = fetch_list(url, allow_local);
        if let Ok(Ok(entries)) = timeout(Duration::from_secs(10), request).await {
            return Ok(entries);
        }
    }
    bail!("no usable tracker list")
}

#[derive(Default)]
pub(super) struct TrackerLists {
    file: String,
    remote: RwLock<Remote>,
}

#[derive(Default)]
struct Remote {
    sources: Sources,
    entries: Vec<String>,
}

impl TrackerLists {
    pub fn new(args: &Args) -> Self {
        let path = args.path.join("trackers.txt");
        let file = if !args.offline && path.is_file() {
            local_list(&path).unwrap_or_else(|error| {
                tracing::warn!(%error, "cannot read trackers.txt");
                String::new()
            })
        } else {
            String::new()
        };
        Self {
            file,
            ..Default::default()
        }
    }

    async fn refresh(&self, sources: &Sources, allow_local: bool) {
        let urls = sources.candidates(allow_local);
        loop {
            let wait = match first_available(&urls).await {
                Ok(entries) => {
                    let count = entries.len();
                    *self.remote.write() = Remote {
                        sources: sources.clone(),
                        entries,
                    };
                    tracing::info!(count, "updated remote tracker list");
                    REFRESH
                }
                Err(_) => {
                    // Tracker list URLs can contain access tokens. Never log the URL.
                    tracing::warn!("cannot update tracker list, keeping previous trackers");
                    Duration::from_secs(15 * 60)
                }
            };
            sleep(wait).await;
        }
    }
}

impl Engine {
    /// Keep a single refresh in progress. Changing the source drops its future.
    /// No peer request or settings update waits for the remote server.
    pub async fn watch_trackers(&self, mut settings: watch::Receiver<Arc<Settings>>) {
        if self.args.offline {
            return;
        }
        loop {
            let sources = Sources::from_settings(&settings.borrow_and_update());
            *self.lists.remote.write() = Remote::default();
            tokio::select! {
                changed = settings.wait_for(|next| Sources::from_settings(next) != sources) => {
                    if changed.is_err() {
                        return;
                    }
                }
                _ = self.lists.refresh(&sources, self.args.allow_local_sources),
                    if sources.enabled() => return,
            }
        }
    }

    pub(super) fn trackers(
        &self,
        original: &[String],
        private: bool,
        settings: &Settings,
    ) -> Vec<String> {
        if self.args.offline {
            return Vec::new();
        }
        let mode = if private { 0 } else { settings.retrackers_mode };
        let remote = self.lists.remote.read();
        let mut candidates = Vec::new();
        if mode < 2 {
            candidates.extend(original.iter().map(String::as_str));
        }
        if matches!(mode, 1 | 3) {
            if remote.sources == Sources::from_settings(settings) {
                candidates.extend(remote.entries.iter().map(String::as_str));
            }
            candidates.extend(lines(&settings.default_trackers));
        }
        if !private && mode != 2 {
            candidates.extend(lines(&self.lists.file));
        }
        let web = !private && super::webtorrent::enabled(&self.args, settings);
        let candidates = candidates.into_iter().filter(|url| {
            web || !url
                .get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("wss:"))
        });
        filter(candidates, self.args.allow_local_sources)
    }
}

fn local_list(path: &Path) -> Result<String> {
    let mut list = String::new();
    File::open(path)?
        .take(MAX_LIST as u64 + 1)
        .read_to_string(&mut list)?;
    ensure!(list.len() <= MAX_LIST, "tracker list exceeds 64 KiB");
    Ok(list)
}

async fn fetch_list(source: &str, allow_local: bool) -> Result<Vec<String>> {
    let mut url = Url::parse(source)?;
    for _ in 0..=5 {
        let response = get_url(&url, allow_local).await?;
        if response.status().is_redirection() {
            let location = response
                .headers()
                .get(LOCATION)
                .context("missing redirect")?;
            let next = url.join(location.to_str()?)?;
            ensure!(
                url.scheme() != "https" || next.scheme() == "https",
                "refusing insecure tracker list redirect"
            );
            url = next;
            continue;
        }
        let text = read_bounded(response, MAX_LIST).await?;
        let entries = filter(lines(std::str::from_utf8(&text)?), allow_local);
        ensure!(!entries.is_empty(), "tracker list has no usable URLs");
        return Ok(entries);
    }
    bail!("too many redirects")
}

fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('#'))
}

fn filter<'a>(candidates: impl Iterator<Item = &'a str>, allow_local: bool) -> Vec<String> {
    let mut seen = HashSet::new();
    candidates
        .filter(|entry| {
            if entry.len() > 2048 {
                return false;
            }
            let Ok(url) = Url::parse(entry) else {
                return false;
            };
            if !matches!(url.scheme(), "udp" | "http" | "https" | "wss")
                || (url.scheme() == "wss"
                    && (!url.username().is_empty()
                        || url.password().is_some()
                        || url.fragment().is_some()))
                || url.port_or_known_default().is_none_or(|port| port == 0)
                || url.host().is_none()
            {
                return false;
            }
            (allow_local || public_host(&url)) && seen.insert(url)
        })
        .take(MAX_TRACKERS)
        .map(str::to_owned)
        .collect()
}

fn public_host(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(addr)) => is_public(addr.into()),
        Some(Host::Ipv6(addr)) => is_public(addr.into()),
        Some(Host::Domain(host)) => {
            // The url crate treats IPv4 literals on udp:// as opaque hosts.
            let host = host.trim_end_matches('.').to_ascii_lowercase();
            if let Ok(ip) = host.parse::<IpAddr>() {
                return is_public(ip);
            }
            host.contains('.')
                && !host.ends_with(".local")
                && !host.ends_with(".localhost")
                && !host.contains('%')
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, response::Redirect, routing::get};
    use clap::Parser;
    use tokio::net::TcpListener;
    use tokio_util::task::AbortOnDropHandle;

    #[test]
    fn filter_handles_udp_ip_literals_comments_and_duplicates() {
        let text = "\u{feff}# comment\r\nudp://127.0.0.1:101/announce
            udp://192.168.10.1:123/announce
            udp://8.8.8.8:1234/announce
            http://tracker.example.org/announce
            http://tracker.example.org/announce
            udp://tracker.example.org/announce
            http://[::1]:8000/
            udp://tracker.LOCAL.:1234/announce
            file:///tmp/nothing
            udp://8.8.8.8:0/announce";
        let entries = filter(lines(text), false);
        assert_eq!(
            entries,
            [
                "udp://8.8.8.8:1234/announce",
                "http://tracker.example.org/announce"
            ]
        );
    }

    #[test]
    fn mirrors_are_opt_in_ordered_and_deduplicated() {
        let mut settings = Settings::default();
        assert!(!Sources::from_settings(&settings).enabled());
        settings.use_tracker_mirrors = true;
        let sources = Sources::from_settings(&settings);
        assert!(sources.enabled());
        assert_eq!(sources.candidates(true), MIRRORS.map(|url| (url, false)));

        settings.trackers_list_url = format!(" {} ", MIRRORS[1]);
        let sources = Sources::from_settings(&settings);
        assert_eq!(
            sources.candidates(true),
            [
                (MIRRORS[1], true),
                (MIRRORS[0], false),
                (MIRRORS[2], false),
                (MIRRORS[3], false)
            ]
        );

        for mode in [0, 2] {
            settings.retrackers_mode = mode;
            assert!(!Sources::from_settings(&settings).enabled());
        }
        settings.retrackers_mode = 3;
        settings.use_tracker_mirrors = false;
        assert_eq!(
            Sources::from_settings(&settings).candidates(false),
            [(MIRRORS[1], false)]
        );
    }

    #[tokio::test]
    async fn private_and_disabled_modes_exclude_custom_trackers() -> Result<()> {
        let root = tempfile::tempdir()?;
        let file = root.path().join("trackers.txt");
        std::fs::write(&file, "udp://tracker.example.com:80/announce\n")?;
        let mut args = Args::parse_from(["test", "--path", root.path().to_str().unwrap()]);
        let engine = Engine::new(Arc::new(args.clone()));
        let mut settings = Settings {
            default_trackers: "https://mirror.example.com/announce".into(),
            ..Default::default()
        };
        let original = ["https://private.example.com/announce".to_string()];
        assert_eq!(engine.trackers(&original, true, &settings), original);
        assert_eq!(engine.trackers(&original, false, &settings).len(), 3);
        settings.retrackers_mode = 2;
        assert!(engine.trackers(&original, false, &settings).is_empty());
        settings.retrackers_mode = 3;
        let replacement = engine.trackers(&original, false, &settings);
        assert_eq!(replacement.len(), 2);
        assert!(!replacement.contains(&original[0]));

        args.offline = true;
        let offline = Engine::new(Arc::new(args));
        assert!(offline.trackers(&original, false, &settings).is_empty());
        assert!(offline.trackers(&original, true, &settings).is_empty());
        std::fs::write(&file, vec![b'x'; MAX_LIST + 1])?;
        assert!(local_list(&file).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn refresh_only_publishes_the_current_source_and_limits_response_size() -> Result<()> {
        let http = TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", http.local_addr()?);
        let routes = Router::new()
            .route("/redirect", get(|| async { Redirect::temporary("/one") }))
            .route(
                "/one",
                get(|| async { "http://one.example.org/announce\n" }),
            )
            .route(
                "/two",
                get(|| async { "http://two.example.org/announce\n" }),
            )
            .route("/huge", get(|| async { "x".repeat(MAX_LIST + 1) }))
            .route("/empty", get(|| async { " # no entries \n" }));
        let _http =
            AbortOnDropHandle::new(tokio::spawn(async move { axum::serve(http, routes).await }));

        assert!(fetch_list(&format!("{base}/huge"), true).await.is_err());
        assert!(fetch_list(&format!("{base}/empty"), true).await.is_err());
        assert!(fetch_list(&format!("{base}/one"), false).await.is_err());

        let urls = [
            (format!("{base}/empty"), true),
            (format!("{base}/huge"), true),
            (format!("{base}/one"), false),
            (format!("{base}/two"), true),
            (format!("{base}/redirect"), true),
        ];
        let urls = urls.each_ref().map(|(url, local)| (url.as_str(), *local));
        assert_eq!(
            first_available(&urls).await?,
            ["http://two.example.org/announce"]
        );
        assert!(first_available(&urls[..3]).await.is_err());

        let root = tempfile::tempdir()?;
        let args = Args::parse_from([
            "test",
            "--allow-local-sources",
            "--path",
            root.path().to_str().unwrap(),
        ]);
        let engine = Arc::new(Engine::new(Arc::new(args)));
        let mut settings = Settings {
            default_trackers: "https://fallback.example.com/announce".into(),
            ..Default::default()
        };
        assert!(
            settings
                .update(serde_json::json!({"TrackersListURL": "file:///x"}))
                .is_err()
        );
        let (sender, receiver) = watch::channel(Arc::new(settings.clone()));
        let watcher = engine.clone();
        let worker = AbortOnDropHandle::new(tokio::spawn(async move {
            watcher.watch_trackers(receiver).await;
        }));
        for (endpoint, name) in [("redirect", "one"), ("two", "two")] {
            settings.trackers_list_url = format!("{base}/{endpoint}");
            // An earlier result must never leak across a settings change.
            assert_eq!(
                engine.trackers(&[], false, &settings),
                [settings.default_trackers.clone()]
            );
            sender.send_replace(Arc::new(settings.clone()));
            timeout(Duration::from_secs(3), async {
                loop {
                    let entries = engine.trackers(&[], false, &settings);
                    if entries.len() == 2 {
                        assert_eq!(entries[0], format!("http://{name}.example.org/announce"));
                        assert_eq!(entries[1], settings.default_trackers);
                        break;
                    }
                    sleep(Duration::from_millis(5)).await;
                }
            })
            .await?;
        }
        drop(sender);
        timeout(Duration::from_secs(1), worker).await??;
        Ok(())
    }
}
