//! Coarse client identification for the local administrator. A User-Agent is
//! a claim, never proof of identity. Never put its raw value in the journal.

use axum::http::{HeaderMap, header};
use serde::{Deserialize, Serialize};

use super::{ApiError, Result, rules};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Category {
    Search,
    Ai,
    Seo,
    Social,
    Monitoring,
    Scanners,
    Other,
    Tools,
    Empty,
}

#[derive(Clone, Copy, Serialize)]
pub(super) struct Client {
    pub name: &'static str,
    pub category: Option<Category>,
}

impl Client {
    pub fn is_bot(self) -> bool {
        !matches!(
            self.category,
            None | Some(Category::Tools | Category::Empty)
        )
    }
}

fn classify(ua: &str) -> Client {
    use Category::*;

    if ua.trim().is_empty() {
        return Client {
            name: "—",
            category: Some(Empty),
        };
    }

    // Match distinctive product names before the generic browser tokens.
    // HTTP libraries are common in native TV clients. Keep them distinct
    // from scanners and do not block them by default.
    const CATALOG: &[(Category, &str, &[&str])] = &[
        (Scanners, "Nuclei", &["nuclei"]),
        (Scanners, "sqlmap", &["sqlmap"]),
        (Scanners, "ZGrab", &["zgrab"]),
        (Scanners, "Nmap", &["nmap scripting engine", "nmap/"]),
        (Scanners, "Nikto", &["nikto"]),
        (Scanners, "WPScan", &["wpscan"]),
        (Scanners, "Censys", &["censys"]),
        (
            Scanners,
            "Netcraft",
            &["netcraftsurveyagent", "netcraftsurvey"],
        ),
        (Scanners, "masscan", &["masscan"]),
        (Scanners, "InternetMeasurement", &["internetmeasurement"]),
        (Ai, "OpenAI", &["gptbot", "chatgpt-user", "oai-searchbot"]),
        (
            Ai,
            "Anthropic",
            &["claudebot", "claude-web", "anthropic-ai"],
        ),
        (Ai, "Perplexity", &["perplexitybot", "perplexity-user"]),
        (Ai, "Meta", &["meta-externalagent", "meta-externalfetcher"]),
        (Ai, "Common Crawl", &["ccbot"]),
        (Ai, "Bytespider", &["bytespider"]),
        (Ai, "Amazonbot", &["amazonbot"]),
        (Search, "Googlebot", &["googlebot", "google-inspectiontool"]),
        (
            Search,
            "Yandex",
            &["yandexbot", "yandeximages", "yandexmobilebot"],
        ),
        (Search, "Bing", &["bingbot", "bingpreview"]),
        (Search, "Applebot", &["applebot"]),
        (Search, "DuckDuckGo", &["duckduckbot"]),
        (Search, "Baidu", &["baiduspider"]),
        (Search, "PetalBot", &["petalbot"]),
        (Seo, "Ahrefs", &["ahrefsbot", "ahrefssiteaudit"]),
        (Seo, "Semrush", &["semrushbot"]),
        (Seo, "Majestic", &["mj12bot"]),
        (Seo, "Moz", &["dotbot"]),
        (Seo, "Screaming Frog", &["screaming frog"]),
        (Social, "Telegram", &["telegrambot"]),
        (Social, "Facebook", &["facebookexternalhit", "facebookbot"]),
        (Social, "X", &["twitterbot"]),
        (Social, "Discord", &["discordbot"]),
        (Social, "WhatsApp", &["whatsapp"]),
        (Social, "Slack", &["slackbot"]),
        (Social, "VK", &["vkshare"]),
        (Monitoring, "UptimeRobot", &["uptimerobot"]),
        (Monitoring, "Pingdom", &["pingdom"]),
        (
            Monitoring,
            "Better Uptime",
            &["better uptime", "betteruptime"],
        ),
        (Monitoring, "StatusCake", &["statuscake"]),
        (Monitoring, "Prometheus", &["prometheus/"]),
        (Tools, "curl", &["curl/"]),
        (Tools, "Wget", &["wget/"]),
        (
            Tools,
            "Python",
            &[
                "python-requests",
                "python-httpx",
                "python-urllib",
                "aiohttp",
            ],
        ),
        (Tools, "Java", &["java/", "apache-httpclient"]),
        (Tools, "Node.js", &["node-fetch", "axios/", "undici"]),
        (Tools, "Go", &["go-http-client"]),
        (Tools, "OkHttp", &["okhttp"]),
    ];
    for &(category, name, markers) in CATALOG {
        if markers.iter().any(|marker| ua.contains(marker)) {
            return Client {
                name,
                category: Some(category),
            };
        }
    }

    // CUBOT is an Android phone brand and can appear as a model token
    // followed by a semicolon in a regular browser's User-Agent.
    let bot_token = ua
        .split([' ', '(', ')', '/', ';'])
        .any(|word| word.ends_with("bot") && word != "cubot");
    if bot_token
        || ["crawler", "spider", "slurp"]
            .iter()
            .any(|piece| ua.contains(piece))
    {
        return Client {
            name: "Bot",
            category: Some(Other),
        };
    }

    let name = [
        ("vimu", "ViMu"),
        ("gtvbox", "ViMu"),
        ("vokino", "VoKino"),
        ("lampa", "Lampa"),
        ("prisma", "PRISMA"),
        ("exoplayer", "ExoPlayer"),
        ("androidx.media3", "Media3"),
        ("vlc", "VLC"),
        ("lavf/", "FFmpeg"),
        ("kodi/", "Kodi"),
        ("applecoremedia", "Apple CoreMedia"),
        ("cfnetwork/", "CFNetwork"),
        ("tizen", "Tizen"),
        ("web0s", "webOS"),
        ("webos", "webOS"),
        ("firefox/", "Firefox"),
        ("edg/", "Edge"),
        ("chrome/", "Chrome"),
        ("safari/", "Safari"),
        ("mozilla/", "Browser"),
    ]
    .into_iter()
    .find(|(marker, _)| ua.contains(marker))
    .map_or("—", |(_, name)| name);
    Client {
        name,
        category: None,
    }
}

pub(super) fn validate(text: &str) -> Result<()> {
    for (index, (line, value)) in rules(text).enumerate() {
        if index >= 32
            || !(2..=80).contains(&value.len())
            || !value.bytes().all(|c| c.is_ascii_graphic() || c == b' ')
        {
            return Err(ApiError::bad(format!(
                "Проверьте User-Agent, строка {line}. До 32 правил по 2–80 символов ASCII."
            )));
        }
    }
    Ok(())
}

pub(super) struct Signatures {
    allow: Vec<String>,
    deny: Vec<String>,
}

impl Signatures {
    pub fn new(allowed: &str, blocked: &str) -> Self {
        let build = |text: &str| {
            rules(text)
                .map(|(_, value)| value.to_ascii_lowercase())
                .collect()
        };
        Self {
            allow: build(allowed),
            deny: build(blocked),
        }
    }

    pub fn inspect(
        &self,
        headers: &HeaderMap,
        blocked: &[Category],
    ) -> (Client, Option<&'static str>) {
        let all = headers.get_all(header::USER_AGENT);
        let mut values = all.iter();
        let value = values.next().map(|v| v.as_bytes()).unwrap_or_default();
        if values.next().is_some() || value.len() > 4096 {
            return (classify(""), Some("invalid_agent"));
        }
        let ua = String::from_utf8_lossy(value).to_ascii_lowercase();
        let client = classify(&ua);
        let reason = if self.deny.iter().any(|item| ua.contains(item)) {
            Some("agent_rule")
        } else if client.category.is_some_and(|kind| blocked.contains(&kind))
            && !self.allow.iter().any(|item| ua.contains(item))
        {
            Some("bot_category")
        } else {
            None
        };
        (client, reason)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_clients_and_rule_exceptions() {
        let signatures = Signatures::new("MyMonitor", "denied");
        let inspect = |agent: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::USER_AGENT, agent.parse().unwrap());
            signatures.inspect(&headers, &[Category::Scanners, Category::Search])
        };
        assert_eq!(inspect("Googlebot/2.1").1, Some("bot_category"));
        assert_eq!(inspect("GoOgleBot myMONITOR").1, None);
        assert_eq!(inspect("GoOgleBot myMONITOR Denied").1, Some("agent_rule"));
        assert_eq!(inspect("Nuclei").1, Some("bot_category"));
        assert_eq!(inspect("YOURSPIDER").0.category, Some(Category::Other));
        assert_eq!(inspect("ViMu/11.0").0.name, "ViMu");
        assert_eq!(inspect("net.gtvbox.videoplayer").0.name, "ViMu");
        for agent in [
            "Lampa",
            "PRISMA",
            "VoKino",
            "OkHttp/4",
            "VLC/3",
            "curl/8",
            "",
            "Mozilla/5.0 (Android; CUBOT; Mobile) Chrome/1",
        ] {
            let (client, denied) = inspect(agent);
            assert!(!client.is_bot() && denied.is_none(), "{agent}");
        }
    }
}
