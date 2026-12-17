use anyhow::{Context, Result, bail, ensure};
use axum::body::Bytes;
use futures_util::{StreamExt, stream};
use quick_xml::{Reader, events::Event};
use serde::Deserialize;
use time::{
    OffsetDateTime,
    format_description::well_known::{Rfc2822, Rfc3339},
};
use url::Url;

use super::{Hit, LIMIT};
use crate::{
    config::{Indexer, MIB},
    links::{Source, get_url, read_bounded},
};

#[derive(Deserialize)]
struct Feed {
    channel: Channel,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Channel {
    #[serde(rename = "item")]
    items: Vec<Item>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Item {
    title: String,
    #[serde(rename = "pubDate")]
    date: String,
    link: String,
    size: u64,
    jackettindexer: String,
    prowlarrindexer: String,
    enclosure: Vec<Enclosure>,
    #[serde(rename = "attr")]
    attributes: Vec<Attribute>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Enclosure {
    #[serde(rename = "@url")]
    url: String,
    #[serde(rename = "@length")]
    length: u64,
}

#[derive(Deserialize)]
struct Attribute {
    #[serde(rename = "@name")]
    name: String,
    #[serde(rename = "@value")]
    value: String,
}

fn size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut suffix = "B";
    for unit in ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"] {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        suffix = unit;
    }
    format!("{value:.1} {suffix}")
}

impl Item {
    fn into_hit(self) -> Hit {
        let created = OffsetDateTime::parse(&self.date, &Rfc2822)
            .or_else(|_| OffsetDateTime::parse(&self.date, &Rfc3339))
            .unwrap_or_else(|_| OffsetDateTime::now_utc());
        let mut result = Hit {
            name: self.title.clone(),
            title: self.title,
            link: self.link,
            size: size(self.size),
            tracker: if self.jackettindexer.is_empty() {
                self.prowlarrindexer
            } else {
                self.jackettindexer
            },
            create_date: created.format(&Rfc3339).unwrap_or_default(),
            ..Default::default()
        };
        if let Some(first) = self.enclosure.into_iter().next() {
            if !first.url.is_empty() {
                result.link = first.url;
            }
            if first.length != 0 {
                result.size = size(first.length);
            }
        }
        for attr in self.attributes {
            match attr.name.as_str() {
                "magneturl" => result.magnet = attr.value,
                "seeders" => result.seed = attr.value.parse().unwrap_or_default(),
                "peers" => result.peer = attr.value.parse().unwrap_or_default(),
                "imdbid" => result.imdbid = attr.value,
                "infohash" => result.hash = attr.value,
                _ => {}
            }
        }
        if result.magnet.is_empty() && result.link.starts_with("magnet:") {
            result.magnet.clone_from(&result.link);
        }
        if let Ok(source) = Source::parse(&result.magnet, false) {
            result.hash = source.hash;
        }
        result
    }
}

fn endpoint(config: &Indexer, query: Option<&str>) -> Result<Url> {
    let host = config.host.trim().trim_end_matches('/');
    ensure!(!host.is_empty(), "missing host");
    let base = if host.contains("://") {
        host.to_owned()
    } else {
        format!("http://{host}")
    };
    let mut url = Url::parse(&base)?;
    ensure!(
        url.query().is_none() && url.fragment().is_none(),
        "expected an indexer base URL"
    );
    if !url.path().ends_with("/api") {
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid host"))?
            .pop_if_empty()
            .push("api");
    }
    {
        let mut fields = url.query_pairs_mut();
        fields.append_pair("apikey", &config.key);
        if let Some(value) = query {
            fields.append_pair("t", "search").append_pair("q", value);
            let cats = match config.cat_type.as_str() {
                "all" => "",
                "manual" => &config.categories,
                _ => "5000,2000",
            };
            if !cats.is_empty() {
                fields.append_pair("cat", cats);
            }
        } else {
            fields.append_pair("t", "caps");
        }
    }
    Ok(url)
}

fn check_xml(bytes: &[u8], expected: &[u8]) -> Result<()> {
    let mut reader = Reader::from_reader(bytes);
    let mut depth = 0;
    let mut found = false;
    let mut items = 0;
    loop {
        let event = reader.read_event()?;
        match event {
            Event::Start(ref tag) | Event::Empty(ref tag) => {
                if depth == 0 {
                    ensure!(
                        !found && tag.local_name().as_ref() == expected,
                        "unexpected indexer response"
                    );
                    found = true;
                }
                if tag.local_name().as_ref() == b"item" {
                    items += 1;
                    ensure!(items <= 5000, "too many Torznab results");
                }
                if matches!(event, Event::Start(_)) {
                    depth += 1;
                    ensure!(depth <= 32, "too many XML levels");
                }
            }
            Event::End(_) => depth -= 1,
            Event::DocType(_) => bail!("unexpected XML declaration"),
            Event::Eof => break,
            _ => {}
        }
    }
    ensure!(depth == 0 && found, "missing XML root");
    Ok(())
}

async fn fetch(config: &Indexer, query: Option<&str>, allow_local: bool) -> Result<Bytes> {
    let url = endpoint(config, query)?;
    let response = get_url(&url, allow_local)
        .await
        .context("indexer unavailable")?;
    read_bounded(response, 4 * MIB as usize)
        .await
        .context("could not read indexer response")
}

pub(super) async fn test(config: &Indexer, allow_local: bool) -> Result<()> {
    let xml = fetch(config, None, allow_local).await?;
    check_xml(&xml, b"caps")
}

pub(super) async fn search(
    configs: &[Indexer],
    query: &str,
    index: Option<usize>,
    allow_local: bool,
) -> Vec<Hit> {
    let sources = configs
        .iter()
        .enumerate()
        .filter(|(i, c)| index.is_none_or(|selected| selected == *i) && !c.host.is_empty())
        .map(|(_, c)| c.clone())
        .collect::<Vec<_>>();
    let mut batches = stream::iter(sources)
        .map(|config| async move {
            let xml = fetch(&config, Some(query), allow_local).await?;
            check_xml(&xml, b"rss")?;
            let feed: Feed = quick_xml::de::from_reader(xml.as_ref())?;
            Ok::<_, anyhow::Error>(feed.channel.items)
        })
        .buffered(3);
    let mut result = Vec::new();
    while let Some(batch) = batches.next().await {
        match batch {
            Ok(items) => result.extend(
                items
                    .into_iter()
                    .take(LIMIT - result.len())
                    .map(Item::into_hit),
            ),
            Err(error) => tracing::warn!(%error,"indexer search failed"),
        }
        if result.len() == LIMIT {
            break;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_namespaced_attributes_and_binary_size() -> Result<()> {
        let xml=br#"<rss xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel><item>
            <title>Demo &amp; Tests</title><prowlarrindexer>Local</prowlarrindexer>
            <enclosure url="magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567" length="1572864"/>
            <torznab:attr name="seeders" value="15"/><torznab:attr name="peers" value="22"/>
        </item></channel></rss>"#;
        check_xml(xml, b"rss")?;
        let feed: Feed = quick_xml::de::from_reader(xml.as_slice())?;
        let result = feed.channel.items.into_iter().next().unwrap().into_hit();
        assert_eq!(result.seed, 15);
        assert_eq!(result.peer, 22);
        assert_eq!(result.size, "1.5 MiB");
        assert_eq!(result.tracker, "Local");
        assert_eq!(result.hash, "0123456789abcdef0123456789abcdef01234567");
        assert_eq!(result.title, "Demo & Tests");
        let indexer = Indexer {
            host: "127.0.0.1:9696/1/api/".to_owned(),
            ..Default::default()
        };
        let url = endpoint(&indexer, Some("réel"))?;
        assert_eq!(url.path(), "/1/api");
        assert!(
            url.query_pairs()
                .any(|(key, value)| key == "cat" && value == "5000,2000")
        );
        Ok(())
    }
}
