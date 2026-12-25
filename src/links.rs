use std::{
    io::{Read, Write},
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use bytes::{Bytes, BytesMut};
use data_encoding::BASE32_NOPAD;
use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use num_bigint::BigUint;
use reqwest::{Client, Response, header::LOCATION};
use url::Url;

use crate::{
    config::{MAX_META, MAX_TRACKERS},
    metainfo::{Labels, Metadata, Record},
};

const ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const MAX_LINK: usize = 64 * 1024;
const MAX_TOKEN: usize = 16 * 1024;

#[derive(Default, Debug)]
pub struct Source {
    pub hash: String,
    pub name: String,
    pub trackers: Vec<String>,
    pub peers: Vec<SocketAddr>,
    pub labels: Labels,
    pub metadata: Option<Metadata>,
}

pub fn hash_id(value: &str) -> Result<String> {
    let value = value.trim();
    match value.len() {
        40 if value.bytes().all(|c| c.is_ascii_hexdigit()) => Ok(value.to_ascii_lowercase()),
        32 => Ok(hex::encode(
            BASE32_NOPAD.decode(value.to_ascii_uppercase().as_bytes())?,
        )),
        _ => bail!("expected a 40-character hex or 32-character base32 info hash"),
    }
}

impl Source {
    pub fn from_bytes(bytes: Bytes) -> Result<Self> {
        let metadata = Metadata::parse(bytes)?;
        Ok(Self {
            hash: metadata.hash.clone(),
            name: metadata.name.clone(),
            trackers: metadata.trackers.clone(),
            metadata: Some(metadata),
            ..Default::default()
        })
    }

    pub fn parse(link: &str, allow_local: bool) -> Result<Self> {
        let link = link.trim();
        ensure!(link.len() <= MAX_LINK, "link too long");
        if let Some(token) = link.strip_prefix("torrs://") {
            return unpack(token);
        }
        if link.len() > 45 && link.bytes().all(|c| c.is_ascii_alphanumeric()) {
            return unpack(link);
        }
        if !link.contains(':') {
            return Ok(Self {
                hash: hash_id(link)?,
                ..Default::default()
            });
        }
        let url = Url::parse(link)?;
        ensure!(url.scheme() == "magnet", "unsupported link scheme");
        let mut source = Self::default();
        for (key, value) in url.query_pairs() {
            match key.as_ref() {
                "xt" if value.to_ascii_lowercase().starts_with("urn:btih:") => {
                    let hash = hash_id(&value[9..])?;
                    ensure!(
                        source.hash.is_empty() || source.hash == hash,
                        "ambiguous info hash"
                    );
                    source.hash = hash;
                }
                "dn" if value.len() <= 2048 => source.name = value.into_owned(),
                "tr" if value.len() <= 2048 && source.trackers.len() < MAX_TRACKERS => {
                    source.trackers.push(value.into_owned());
                }
                "x.pe" if source.peers.len() < 16 => {
                    if let Ok(peer) = value.parse::<SocketAddr>()
                        && (allow_local || is_public(peer.ip()))
                    {
                        source.peers.push(peer);
                    }
                }
                _ => {}
            }
        }
        ensure!(!source.hash.is_empty(), "magnet is missing a v1 btih hash");
        Ok(source)
    }

    pub async fn resolve_link(link: &str, allow_local: bool) -> Result<Self> {
        let link = link.trim().replace("&amp;", "&");
        ensure!(link.len() <= MAX_LINK, "link too long");
        if !link.to_ascii_lowercase().starts_with("http:")
            && !link.to_ascii_lowercase().starts_with("https:")
        {
            return Self::parse(&link, allow_local);
        }
        let mut url = Url::parse(&link)?;
        for _ in 0..=5 {
            if url.scheme() == "magnet" {
                return Self::parse(url.as_str(), allow_local);
            }
            let response = get_url(&url, allow_local).await?;
            if response.status().is_redirection() {
                let location = response
                    .headers()
                    .get(LOCATION)
                    .context("missing redirect location")?;
                url = url.join(location.to_str()?)?;
                continue;
            }
            let bytes = read_bounded(response, MAX_META).await?;
            return Self::from_bytes(bytes);
        }
        bail!("too many redirects")
    }
}

pub async fn read_bounded(mut response: Response, max: usize) -> Result<Bytes> {
    ensure!(
        response.status().is_success(),
        "upstream returned {}",
        response.status()
    );
    ensure!(
        response.content_length().unwrap_or_default() <= max as u64,
        "response too large"
    );
    let mut buffer = BytesMut::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        ensure!(buffer.len() + chunk.len() <= max, "response too large");
        buffer.extend_from_slice(&chunk);
    }
    Ok(buffer.freeze())
}

pub fn is_public(addr: IpAddr) -> bool {
    match addr.to_canonical() {
        IpAddr::V4(ip) => {
            let [a, b, _, _] = ip.octets();
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_documentation()
                || a == 0
                || a >= 224
                || (a == 100 && (64..128).contains(&b))
                || (a == 198 && (18..=19).contains(&b)))
        }
        IpAddr::V6(ip) => {
            (ip.segments()[0] & 0xe000) == 0x2000 && ip.segments()[..2] != [0x2001, 0x0db8]
        }
    }
}

/// Validate each redirect separately and use only the addresses checked here.
pub async fn get_url(url: &Url, allow_local: bool) -> Result<Response> {
    get_with_timeout(url, allow_local, Duration::from_secs(20)).await
}

pub(crate) async fn get_with_timeout(
    url: &Url,
    allow_local: bool,
    limit: Duration,
) -> Result<Response> {
    Ok(checked_get(url, allow_local, limit)
        .await?
        .send()
        .await
        .map_err(reqwest::Error::without_url)?)
}

pub(crate) async fn checked_get(
    url: &Url,
    allow_local: bool,
    limit: Duration,
) -> Result<reqwest::RequestBuilder> {
    checked_request(reqwest::Method::GET, url, allow_local, limit).await
}

pub(crate) async fn checked_request(
    method: reqwest::Method,
    url: &Url,
    allow_local: bool,
    limit: Duration,
) -> Result<reqwest::RequestBuilder> {
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "only HTTP(S) URLs are allowed"
    );
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "credentials in URL are unsupported"
    );
    let host = url
        .host_str()
        .context("missing host")?
        .trim_matches(['[', ']']);
    let port = url.port_or_known_default().context("missing port")?;
    let addresses: Vec<_> = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::lookup_host((host, port)),
    )
    .await??
    .filter(|a| allow_local || is_public(a.ip()))
    .collect();
    ensure!(
        !addresses.is_empty(),
        "unavailable or restricted source address"
    );
    let client = Client::builder()
        .no_proxy()
        .resolve_to_addrs(host, &addresses)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(limit)
        .user_agent(crate::VERSION)
        .build()?;
    Ok(client.request(method, url.clone()))
}

pub fn pack(record: &Record) -> Result<String> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(&hex::decode(&record.hash)?)?;
    let mut write_field = |tag: u8, value: &str| -> Result<()> {
        let value = value.trim();
        if !value.is_empty() {
            encoder.write_all(&[tag])?;
            encoder.write_all(&u16::try_from(value.len())?.to_le_bytes())?;
            encoder.write_all(value.as_bytes())?;
        }
        Ok(())
    };
    write_field(0, &record.labels.title)?;
    write_field(1, &record.labels.poster)?;
    write_field(3, &record.labels.category)?;
    let mut remaining = 8 * 1024;
    for tracker in &record.trackers {
        if tracker.len() > remaining {
            break;
        }
        write_field(2, tracker)?;
        remaining -= tracker.len();
    }
    if record.torrent_size != 0 {
        encoder.write_all(&[4])?;
        encoder.write_all(&record.torrent_size.to_le_bytes())?;
    }
    let bytes = encoder.finish()?;
    let number = BigUint::from_bytes_be(&bytes);
    let chars = number.to_radix_be(62);
    ensure!(chars.len() <= MAX_TOKEN, "token too large");
    Ok(chars
        .iter()
        .map(|&i| ALPHABET[i as usize] as char)
        .collect())
}

fn unpack(token: &str) -> Result<Source> {
    ensure!(
        !token.is_empty() && token.len() <= MAX_TOKEN,
        "invalid torrs token size"
    );
    let digits = token
        .bytes()
        .map(|c| match c {
            b'0'..=b'9' => c - b'0',
            b'A'..=b'Z' => c - b'A' + 10,
            b'a'..=b'z' => c - b'a' + 36,
            _ => 255,
        })
        .collect::<Vec<_>>();
    let compressed = BigUint::from_radix_be(&digits, 62)
        .context("invalid base62 token")?
        .to_bytes_be();
    let mut decoded = Vec::new();
    ZlibDecoder::new(&compressed[..])
        .take(MAX_LINK as u64 + 1)
        .read_to_end(&mut decoded)?;
    ensure!(
        (20..=MAX_LINK).contains(&decoded.len()),
        "invalid torrs content"
    );
    let mut source = Source {
        hash: hex::encode(&decoded[..20]),
        ..Default::default()
    };
    let mut fields = &decoded[20..];
    while let Some((&tag, rest)) = fields.split_first() {
        if tag == 4 {
            fields = rest.get(8..).context("truncated torrs size")?;
            continue;
        }
        let (length, rest) = rest
            .split_first_chunk::<2>()
            .context("truncated torrs field")?;
        let (value, rest) = rest
            .split_at_checked(u16::from_le_bytes(*length) as usize)
            .context("truncated torrs value")?;
        let value = std::str::from_utf8(value)?;
        match tag {
            0 => source.labels.title = value.into(),
            1 => source.labels.poster = value.into(),
            2 if source.trackers.len() < MAX_TRACKERS && value.len() <= 2048 => {
                source.trackers.push(value.into())
            }
            3 => source.labels.category = value.into(),
            _ => {}
        }
        fields = rest;
    }
    source.labels.validate()?;
    Ok(source)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "deadbeef00112233445566778899aabbccddeeff";

    #[test]
    fn magnet_and_base32_roundtrip() {
        let b32 = BASE32_NOPAD.encode(&hex::decode(HASH).unwrap());
        assert_eq!(hash_id(&b32).unwrap(), HASH);
        let source = Source::parse(&format!("magnet:?xt=urn:btih:{b32}&dn=E+2&tr=https%3A%2F%2Fexample.org%2F%3Fa%3D1%26b%3D2&so=0-9999999999"), false).unwrap();
        assert_eq!(source.name, "E 2");
        assert_eq!(source.trackers, ["https://example.org/?a=1&b=2"]);
        assert!(Source::parse("file:///etc/hosts", false).is_err());
        assert!(Source::parse("magnet:?xt=broken", false).is_err());
    }

    #[test]
    fn torrs_wire_format() {
        let record = Record {
            hash: HASH.into(),
            name: String::new(),
            timestamp: 0,
            torrent_size: 1 << 36,
            labels: Labels {
                title: "Тест".into(),
                category: "movie".into(),
                ..Default::default()
            },
            media_kind: None,
            trackers: vec!["udp://tracker.example:90/announce".into()],
            peers: vec![],
            private: false,
        };
        let token = pack(&record).unwrap();
        let decoded = Source::parse(&format!("torrs://{token}"), false).unwrap();
        assert_eq!(decoded.hash, record.hash);
        assert_eq!(decoded.labels, record.labels);
        assert_eq!(decoded.trackers, record.trackers);
        assert!(unpack("!abc").is_err());
    }

    #[tokio::test]
    async fn private_urls_are_opt_in() {
        for host in [
            "127.0.0.1",
            "[::1]",
            "[::ffff:127.0.0.1]",
            "169.254.169.254",
        ] {
            let url = Url::parse(&format!("http://{host}/example")).unwrap();
            let err = get_url(&url, false).await.unwrap_err();
            assert!(err.to_string().contains("restricted"));
        }
    }
}
