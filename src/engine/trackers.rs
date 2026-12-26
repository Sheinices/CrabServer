use std::{
    collections::HashSet, fs::File, io::Read, net::IpAddr, path::Path, sync::Arc, time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use futures_util::{StreamExt, future::BoxFuture, stream::FuturesUnordered};
use reqwest::header::LOCATION;
use tokio::{
    sync::watch,
    time::{sleep, timeout},
};
use url::{Host, Url};

use super::Engine;
use crate::{
    config::{Args, MAX_TRACKERS, Settings},
    links::{get_url, is_public, read_bounded},
};

const MAX_LIST: usize = 64 * 1024;
const REFRESH: Duration = Duration::from_secs(12 * 60 * 60);
const LIST_TIMEOUT: Duration = Duration::from_secs(10);
const FALLBACK_DELAY: Duration = Duration::from_secs(1);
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
    // Give earlier sources a head start, but keep their requests alive when
    // trying the next mirror. Four serial timeouts exceed the magnet timeout.
    let mut remaining = sources.iter();
    let mut requests = FuturesUnordered::new();
    loop {
        if let Some(&(url, allow_local)) = remaining.next() {
            requests
                .push(async move { timeout(LIST_TIMEOUT, fetch_list(url, allow_local)).await? });
        }
        tokio::select! {
            result = requests.next() => match result {
                Some(Ok(entries)) => return Ok(entries),
                Some(Err(_)) => continue,
                None => bail!("no usable tracker list"),
            },
            _ = sleep(FALLBACK_DELAY), if remaining.len() > 0 => {}
        }
    }
}

#[derive(Default)]
pub(super) struct TrackerLists {
    file: String,
    remote: watch::Sender<Remote>,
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
                    self.remote.send_replace(Remote {
                        sources: sources.clone(),
                        entries,
                    });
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
            self.lists.remote.send_replace(Remote::default());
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
        let remote = self.lists.remote.borrow();
        let mut lists: Vec<TrackerList<'_>> = Vec::new();
        if mode < 2 {
            lists.push(Box::new(original.iter().map(String::as_str)));
        }
        if matches!(mode, 1 | 3) {
            if remote.sources == Sources::from_settings(settings) {
                lists.push(Box::new(remote.entries.iter().map(String::as_str)));
            }
            lists.push(Box::new(lines(&settings.default_trackers)));
        }
        if !private && mode != 2 {
            lists.push(Box::new(lines(&self.lists.file)));
        }
        let web = !private && super::webtorrent::enabled(&self.args, settings);
        select_trackers(lists, self.args.allow_local_sources, web)
    }

    /// The first magnet may start before the background list download. Wait
    /// for that source in parallel, within the same timeout and tracker limit.
    pub(super) fn pending_trackers(
        &self,
        initial: &[String],
        private: bool,
        settings: &Settings,
    ) -> Option<BoxFuture<'static, Vec<Url>>> {
        if self.args.offline || private || initial.len() >= MAX_TRACKERS {
            return None;
        }
        let sources = Sources::from_settings(settings);
        if !sources.enabled() {
            return None;
        }
        let mut remote = self.lists.remote.subscribe();
        let allow_local = self.args.allow_local_sources;
        let web = super::webtorrent::enabled(&self.args, settings);
        let mut seen: HashSet<_> = initial
            .iter()
            .filter_map(|url| Url::parse(url).ok())
            .collect();
        let mut web_count = seen.iter().filter(|url| url.scheme() == "wss").count();
        Some(Box::pin(async move {
            // wait_for checks the current value too, covering a refresh that
            // finished between the initial snapshot and this subscription.
            let Ok(list) = remote.wait_for(|list| list.sources == sources).await else {
                return Vec::new();
            };
            let mut extra = Vec::new();
            for entry in &list.entries {
                let allow_web = web && web_count < super::webtorrent::MAX_TRACKERS;
                let Some(url) = tracker_url(entry, allow_local, allow_web) else {
                    continue;
                };
                if seen.insert(url.clone()) {
                    web_count += usize::from(url.scheme() == "wss");
                    extra.push(url);
                    if seen.len() == MAX_TRACKERS {
                        break;
                    }
                }
            }
            extra
        }))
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
        let list = lines(std::str::from_utf8(&text)?);
        let entries = select_trackers(vec![Box::new(list)], allow_local, true);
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

fn tracker_url(entry: &str, allow_local: bool, web: bool) -> Option<Url> {
    if entry.len() > 2048 {
        return None;
    }
    let url = Url::parse(entry).ok()?;
    if !matches!(url.scheme(), "udp" | "http" | "https" | "wss")
        || (url.scheme() == "wss"
            && (!web
                || !url.username().is_empty()
                || url.password().is_some()
                || url.fragment().is_some()))
        || url.port_or_known_default().is_none_or(|port| port == 0)
        || url.host().is_none()
        || (!allow_local && !public_host(&url))
    {
        return None;
    }
    Some(url)
}

type TrackerList<'a> = Box<dyn Iterator<Item = &'a str> + 'a>;

// Take one usable address per source per round, then restore source order.
// A full magnet or downloaded list must not crowd out every fallback.
fn select_trackers(mut lists: Vec<TrackerList<'_>>, allow_local: bool, web: bool) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut selected = vec![Vec::new(); lists.len()];
    loop {
        let before = seen.len();
        for (list, group) in lists.iter_mut().zip(&mut selected) {
            if let Some(entry) = list.find(|entry| {
                tracker_url(entry, allow_local, web).is_some_and(|url| seen.insert(url))
            }) {
                group.push(entry.to_owned());
            }
            if seen.len() == MAX_TRACKERS {
                break;
            }
        }
        if seen.len() == before || seen.len() == MAX_TRACKERS {
            break;
        }
    }
    selected.into_iter().flatten().collect()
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
        let entries = select_trackers(vec![Box::new(lines(text))], false, false);
        assert_eq!(
            entries,
            [
                "udp://8.8.8.8:1234/announce",
                "http://tracker.example.org/announce"
            ]
        );
    }

    #[test]
    fn default_list_keeps_local_and_webtorrent_opt_in() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut args = Args::local(0, root.path())?;
        let mut settings = Settings::default();
        let engine = Engine::new(Arc::new(args.clone()));
        let public = engine.trackers(&[], false, &settings);
        assert_eq!(public.len(), 12.min(MAX_TRACKERS));
        assert!(
            public
                .iter()
                .any(|url| url == "http://bt4.t-ru.org/ann?magnet")
        );
        assert!(public.iter().any(|url| url.starts_with("udp://")));
        assert!(
            public
                .iter()
                .all(|url| !url.starts_with("wss://") && !url.contains(".local"))
        );

        args.allow_local_sources = true;
        settings.enable_webtorrent = true;
        let engine = Engine::new(Arc::new(args));
        let all = engine.trackers(&[], false, &settings);
        assert_eq!(all.len(), 15.min(MAX_TRACKERS));
        assert!(
            all.iter()
                .map(String::as_str)
                .eq(settings.default_trackers.lines().take(MAX_TRACKERS))
        );
        assert!(engine.trackers(&[], true, &settings).is_empty());
        Ok(())
    }

    #[test]
    fn full_magnet_does_not_exclude_other_sources() -> Result<()> {
        let root = tempfile::tempdir()?;
        let file = "http://file.example.com/announce";
        std::fs::write(root.path().join("trackers.txt"), file)?;
        let engine = Engine::new(Arc::new(Args::local(0, root.path())?));
        let original: Vec<_> = (0..MAX_TRACKERS)
            .map(|i| format!("udp://tracker.example.com:{}", 1000 + i))
            .collect();
        let settings = Settings {
            default_trackers: format!("{}\nhttp://example.com:80/announce\n{file}", original[0]),
            ..Default::default()
        };
        let selected = engine.trackers(&original, false, &settings);
        assert_eq!(selected.len(), MAX_TRACKERS);
        assert_eq!(selected[0], original[0]);
        assert!(selected.iter().any(|url| url == file));
        assert!(
            selected
                .iter()
                .any(|url| url == "http://example.com:80/announce")
        );
        assert_eq!(selected.iter().collect::<HashSet<_>>().len(), MAX_TRACKERS);
        assert_eq!(engine.trackers(&original, true, &settings), original);
        Ok(())
    }

    #[test]
    fn mirrors_are_enabled_by_default_and_respect_the_selected_mode() {
        let mut settings = Settings::default();
        let sources = Sources::from_settings(&settings);
        assert!(sources.enabled());
        assert_eq!(sources.candidates(true), MIRRORS.map(|url| (url, false)));

        for mode in [0, 2] {
            settings.retrackers_mode = mode;
            assert!(!Sources::from_settings(&settings).enabled());
        }
        settings.retrackers_mode = 3;
        assert!(Sources::from_settings(&settings).enabled());
        settings.use_tracker_mirrors = false;
        assert!(!Sources::from_settings(&settings).enabled());
    }

    #[test]
    fn custom_tracker_list_has_priority_and_deduplicates_mirrors() {
        let mut settings = Settings {
            trackers_list_url: format!(" {} ", MIRRORS[1]),
            ..Default::default()
        };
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
            use_tracker_mirrors: true,
            ..Default::default()
        };
        let original = ["https://private.example.com/announce".to_string()];
        assert_eq!(engine.trackers(&original, true, &settings), original);
        assert!(
            engine
                .pending_trackers(&original, true, &settings)
                .is_none()
        );
        assert_eq!(engine.trackers(&original, false, &settings).len(), 3);
        settings.retrackers_mode = 2;
        assert!(engine.trackers(&original, false, &settings).is_empty());
        assert!(
            engine
                .pending_trackers(&original, false, &settings)
                .is_none()
        );
        settings.retrackers_mode = 3;
        let replacement = engine.trackers(&original, false, &settings);
        assert_eq!(replacement.len(), 2);
        assert!(!replacement.contains(&original[0]));

        args.offline = true;
        let offline = Engine::new(Arc::new(args));
        assert!(offline.trackers(&original, false, &settings).is_empty());
        assert!(offline.trackers(&original, true, &settings).is_empty());
        assert!(offline.pending_trackers(&[], false, &settings).is_none());
        std::fs::write(&file, vec![b'x'; MAX_LIST + 1])?;
        assert!(local_list(&file).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn pending_trackers_respect_the_original_limits_and_source() -> Result<()> {
        let root = tempfile::tempdir()?;
        let engine = Engine::new(Arc::new(Args::local(0, root.path())?));
        let settings = Settings::default();
        let initial: Vec<_> = (0..MAX_TRACKERS - 1)
            .map(|i| format!("https://tracker.example.org/{i}"))
            .collect();
        let mut pending = engine.pending_trackers(&initial, false, &settings).unwrap();
        engine.lists.remote.send_replace(Remote {
            sources: Sources {
                custom: "https://old.example.org/list".into(),
                mirrors: true,
            },
            entries: vec!["http://old.example.org/announce".into()],
        });
        assert!(futures_util::poll!(&mut pending).is_pending());
        engine.lists.remote.send_replace(Remote {
            sources: Sources::from_settings(&settings),
            entries: vec![
                initial[0].clone(),
                "wss://tracker.example.org".into(),
                "http://127.0.0.1/announce".into(),
                "https://new.example.org/announce".into(),
                "https://overflow.example.org/announce".into(),
            ],
        });
        let extra = timeout(Duration::from_secs(1), pending).await?;
        assert_eq!(extra, [Url::parse("https://new.example.org/announce")?]);
        Ok(())
    }

    #[tokio::test]
    async fn stalled_list_does_not_use_up_the_magnet_timeout() -> Result<()> {
        let http = TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", http.local_addr()?);
        let routes = Router::new()
            .route("/stalled", get(std::future::pending::<String>))
            .route(
                "/ok",
                get(|| async { "https://backup.example.org/announce" }),
            );
        let _http =
            AbortOnDropHandle::new(tokio::spawn(async move { axum::serve(http, routes).await }));
        let stalled = format!("{base}/stalled");
        let ok = format!("{base}/ok");
        let urls = [(stalled.as_str(), true), (ok.as_str(), true)];
        let entries = timeout(Duration::from_secs(4), first_available(&urls)).await??;
        assert_eq!(entries, ["https://backup.example.org/announce"]);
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
            use_tracker_mirrors: false,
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
