//! Minimal outbound Telegram client. No callback URLs, redirects or logging
//! of Bot API request URLs (they contain the token).

use std::{collections::HashSet, io::Read, path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use reqwest::{Client, Proxy, RequestBuilder, multipart, redirect::Policy};
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use super::App;
use crate::{
    config::{Args, MAX_META},
    links::read_bounded,
};

#[derive(Default, Deserialize)]
#[serde(default)]
struct Config {
    #[serde(rename = "HostTG")]
    host: String,
    #[serde(rename = "HostWeb")]
    web: String,
    #[serde(rename = "Socks5")]
    socks: String,
    #[serde(rename = "WhiteIds")]
    allow: Option<Vec<i64>>,
    #[serde(rename = "BlackIds")]
    deny: Option<Vec<i64>>,
}

pub(crate) struct Bot {
    client: Client,
    allowed: HashSet<i64>,
    api: String,
    files: String,
    web: Option<String>,
}

fn read_file(path: &Path, limit: u64) -> Result<String> {
    let mut text = String::new();
    std::fs::File::open(path)?
        .take(limit + 1)
        .read_to_string(&mut text)?;
    ensure!(
        text.len() as u64 <= limit,
        "Telegram configuration file too large"
    );
    Ok(text)
}

fn origin(raw: &str, secure: bool, local: bool) -> Result<String> {
    let url = Url::parse(raw.trim()).context("invalid Telegram address")?;
    let loopback = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(host)) => host == "localhost",
        None => false,
    };
    ensure!(
        url.has_host()
            && (url.scheme() == "https"
                || (url.scheme() == "http" && (!secure || (loopback && local))))
            && url.query().is_none()
            && url.fragment().is_none()
            && url.username().is_empty()
            && url.password().is_none(),
        "use a trusted HTTPS Telegram API address and an HTTP(S) playback address"
    );
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

fn proxy(value: &str) -> Result<Proxy> {
    let value = if value.contains("://") {
        value.to_owned()
    } else {
        format!("socks5h://{value}")
    };
    let url = Url::parse(&value).context("invalid Telegram SOCKS5 proxy")?;
    ensure!(
        matches!(url.scheme(), "socks5" | "socks5h") && url.has_host() && url.port().is_some(),
        "invalid Telegram SOCKS5 proxy"
    );
    Proxy::all(url).map_err(|_| anyhow::anyhow!("invalid Telegram SOCKS5 proxy"))
}

impl Bot {
    pub fn from_args(args: &Args) -> Result<Option<Self>> {
        let token = match (&args.tgtoken, &args.tg_token_file) {
            (None, None) => return Ok(None),
            (Some(token), None) => token.0.clone(),
            (None, Some(path)) => read_file(path, 512).context("read bot token file")?,
            _ => anyhow::bail!("choose a single Telegram token source"),
        };
        ensure!(!args.offline, "Telegram requires network access");
        let token = token.trim();
        ensure!(
            token.len() <= 256
                && token.split_once(':').is_some_and(|(id, key)| {
                    !id.is_empty()
                        && id.bytes().all(|b| b.is_ascii_digit())
                        && !key.is_empty()
                        && key
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                }),
            "invalid Telegram token"
        );
        let config = read_file(&args.path.join("tg.cfg"), 64 * 1024)
            .context("Telegram requires tg.cfg with the allowed user IDs in WhiteIds")?;
        let config: Config =
            serde_json::from_str(&config).map_err(|_| anyhow::anyhow!("invalid tg.cfg"))?;
        let deny: HashSet<_> = config.deny.unwrap_or_default().into_iter().collect();
        let allowed: HashSet<_> = config
            .allow
            .unwrap_or_default()
            .into_iter()
            .filter(|id| *id > 0 && !deny.contains(id))
            .collect();
        ensure!(
            !allowed.is_empty(),
            "tg.cfg must allow at least one private user in WhiteIds"
        );
        let host = match config.host.trim() {
            "" => "https://api.telegram.org".to_owned(),
            value => origin(value, true, args.allow_local_sources)?,
        };
        let web = match config.web.trim() {
            "" => args
                .public_url
                .as_ref()
                .map(|u| u.as_str().trim_end_matches('/').to_owned()),
            value => Some(origin(value, false, false)?),
        };
        let mut builder = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(40));
        if !config.socks.trim().is_empty() {
            builder = builder.proxy(proxy(config.socks.trim())?);
        }
        Ok(Some(Self {
            client: builder.build().context("initialize Telegram client")?,
            allowed,
            api: format!("{host}/bot{token}/"),
            files: format!("{host}/file/bot{token}/"),
            web,
        }))
    }

    pub fn permits(&self, user: i64) -> bool {
        self.allowed.contains(&user)
    }

    pub fn base(&self, app: &App) -> String {
        if let Some(address) = &self.web {
            return address.clone();
        }
        let ip = app
            .listening_addresses()
            .iter()
            .find(|ip| !ip.is_loopback() && !ip.is_unspecified())
            .copied()
            .unwrap_or_else(|| std::net::Ipv4Addr::LOCALHOST.into());
        let addr = std::net::SocketAddr::new(ip, app.http_port());
        format!("http://{addr}")
    }

    async fn result(&self, request: RequestBuilder) -> Result<Value> {
        let response = request.send().await.map_err(reqwest::Error::without_url)?;
        let bytes = read_bounded(response, 2 * 1024 * 1024).await?;
        let mut response: Value = serde_json::from_slice(&bytes)?;
        ensure!(response["ok"] == true, "Bot API request rejected");
        Ok(response["result"].take())
    }

    pub async fn call(&self, method: &'static str, data: Value) -> Result<Value> {
        let request = self
            .client
            .post(format!("{}{method}", self.api))
            .json(&data);
        self.result(request).await
    }

    pub async fn download(&self, id: &str) -> Result<Bytes> {
        let file = self.call("getFile", json!({"file_id":id})).await?;
        let path = file["file_path"].as_str().context("missing file path")?;
        ensure!(
            path.split('/').all(|segment| {
                !matches!(segment, "" | "." | "..")
                    && segment
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            }),
            "invalid file path"
        );
        let response = self
            .client
            .get(format!("{}{path}", self.files))
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        read_bounded(response, MAX_META).await
    }

    pub async fn send_document(&self, chat: i64, name: &'static str, data: Vec<u8>) -> Result<()> {
        let document = multipart::Part::bytes(data).file_name(name);
        let form = multipart::Form::new()
            .text("chat_id", chat.to_string())
            .text("protect_content", "true")
            .part("document", document);
        let request = self
            .client
            .post(format!("{}sendDocument", self.api))
            .multipart(form);
        self.result(request).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TelegramToken;

    #[test]
    fn configuration_is_opt_in_private_and_redacts_the_token() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut args = Args::local(0, dir.path())?;
        let path = dir.path().join("tg.cfg");
        std::fs::write(&path, "{}")?;
        assert!(Bot::from_args(&args)?.is_none());
        args.tgtoken = Some(TelegramToken("1234:local_fixture".into()));
        assert!(!format!("{args:?}").contains("local_fixture"));
        assert!(Bot::from_args(&args).is_err());
        std::fs::write(&path, r#"{"WhiteIds":[1,2,-3],"BlackIds":[2]}"#)?;
        let bot = Bot::from_args(&args)?.unwrap();
        assert!(bot.permits(1));
        assert!(!bot.permits(2));
        assert!(!bot.permits(-3));
        args.offline = true;
        assert!(Bot::from_args(&args).is_err());
        assert!(origin("http://example.org", true, true).is_err());
        assert!(origin("https://proxy:secret@example.org", true, false).is_err());
        Ok(())
    }
}
