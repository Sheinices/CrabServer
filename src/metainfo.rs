mod category;

use std::{cmp::Ordering, net::SocketAddr, sync::Arc};

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::config::{MAX_META, MAX_TRACKERS, MIB};

pub use category::MediaKind;
pub(crate) use category::mime_name;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Labels {
    #[serde(deserialize_with = "nullable_text")]
    pub title: String,
    #[serde(deserialize_with = "nullable_text")]
    pub category: String,
    #[serde(deserialize_with = "nullable_text")]
    pub poster: String,
    #[serde(
        skip_serializing_if = "String::is_empty",
        deserialize_with = "nullable_text"
    )]
    pub data: String,
}

fn nullable_text<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_default())
}

impl Labels {
    pub(crate) fn category_auto(&self) -> bool {
        self.category.trim().is_empty()
    }

    pub fn fallback(&mut self, default: &Labels) {
        if self.title.is_empty() {
            self.title.clone_from(&default.title);
        }
        if self.poster.is_empty() {
            self.poster.clone_from(&default.poster);
        }
        if self.category_auto() {
            self.category.clone_from(&default.category);
        }
        if self.data.is_empty() {
            self.data.clone_from(&default.data);
        }
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(self.title.len() <= 2048, "title is too long");
        ensure!(self.category.len() <= 128, "category is too long");
        ensure!(self.poster.len() <= 8192, "poster URL is too long");
        ensure!(self.data.len() <= 128 * 1024, "data is too long");
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Record {
    pub hash: String,
    pub name: String,
    pub timestamp: u64,
    pub torrent_size: u64,
    #[serde(flatten)]
    pub labels: Labels,
    /// File-derived information, independent of the user's editable category.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_kind: Option<MediaKind>,
    #[serde(default)]
    pub trackers: Vec<String>,
    #[serde(default)]
    pub peers: Vec<SocketAddr>,
    #[serde(default)]
    pub private: bool,
}

impl Record {
    pub fn new(hash: String) -> Self {
        Self {
            hash,
            timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            name: String::new(),
            torrent_size: 0,
            labels: Labels::default(),
            media_kind: None,
            trackers: Vec::new(),
            peers: Vec::new(),
            private: false,
        }
    }

    /// Saved, inactive entries keep only the fields needed for browsing.
    /// The original labels and peer hints remain in the database.
    pub fn compact(&mut self) {
        self.labels.data = String::new();
        self.trackers = Vec::new();
        self.peers = Vec::new();
    }

    pub fn magnet(&self) -> String {
        magnet(&self.hash, &self.name, &self.trackers)
    }
}

pub fn magnet(hash: &str, name: &str, trackers: &[String]) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    if !name.is_empty() {
        query.append_pair("dn", name);
    }
    for tracker in trackers {
        query.append_pair("tr", tracker);
    }
    let params = query.finish();
    let mut link = format!("magnet:?xt=urn:btih:{hash}");
    if !params.is_empty() {
        link.push('&');
        link.push_str(&params);
    }
    link
}

#[derive(Debug, Clone, Serialize)]
pub struct File {
    pub id: usize,
    pub path: String,
    pub length: u64,
    /// Position in the original, unsorted bencoded file list.
    #[serde(skip)]
    pub engine_index: usize,
    #[serde(skip)]
    pub offset: u64,
}

impl File {
    pub fn basename(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }
}

#[derive(Debug)]
pub struct Metadata {
    pub hash: String,
    pub name: String,
    pub files: Arc<[File]>,
    pub total: u64,
    pub piece_length: u64,
    pub trackers: Vec<String>,
    pub peers: Vec<SocketAddr>,
    pub private: bool,
    /// Original torrent bytes. Never serialize the payload or the piece hashes into API responses.
    pub bytes: Bytes,
    info: std::ops::Range<usize>,
}

impl Metadata {
    /// Include the scheduler's one-bit-per-16-KiB chunk map. A small
    /// .torrent with very large pieces can still describe many terabytes.
    pub fn memory_bytes(&self) -> usize {
        let chunks = self.total.div_ceil(self.piece_length) * self.piece_length.div_ceil(16 * 1024);
        chunks.div_ceil(8) as usize
            + self.bytes.len()
            + std::mem::size_of_val(&*self.files)
            + self
                .files
                .iter()
                .map(|file| file.path.capacity())
                .sum::<usize>()
            + self.trackers.iter().map(String::capacity).sum::<usize>()
            + self.name.capacity()
    }

    pub fn parse(bytes: Bytes) -> Result<Self> {
        ensure!(
            bytes.len() <= MAX_META,
            "metainfo exceeds {} MiB",
            MAX_META / MIB as usize
        );
        check_structure(&bytes)?;
        let meta = librqbit::torrent_from_bytes(&bytes).context("invalid torrent file")?;
        let hash = meta.info_hash.as_string();
        let trackers = meta
            .iter_announce()
            .filter_map(|s| std::str::from_utf8(s.as_ref()).ok())
            .filter(|s| s.len() <= 2048)
            .take(MAX_TRACKERS)
            .map(str::to_owned)
            .collect();
        let raw = bytes.slice_ref(meta.info.raw_bytes.as_ref());
        let start = raw.as_ptr() as usize - bytes.as_ptr() as usize;
        let info = start..start + raw.len();
        let fields = meta.info.data;
        let piece_length = u64::from(fields.piece_length);
        ensure!(
            (1..=64 * MIB).contains(&piece_length),
            "invalid torrent piece length"
        );

        // Validate arithmetic before the engine builds its bitfields.
        let total = if let Some(files) = &fields.files {
            let max_files = if crate::ROUTER_LITE { 1024 } else { 20_000 };
            ensure!(files.len() <= max_files, "too many files in torrent");
            files
                .iter()
                .try_fold(0_u64, |sum, f| sum.checked_add(f.length))
                .context("torrent size overflow")?
        } else {
            fields.length.context("missing file length")?
        };
        ensure!(
            (1..=64 * 1024 * 1024 * MIB - 1).contains(&total),
            "invalid torrent size"
        );
        ensure!(
            total.div_ceil(piece_length) * 20 == fields.pieces.as_ref().len() as u64,
            "inconsistent torrent piece count"
        );
        let chunks_per_piece = piece_length.div_ceil(16 * 1024);
        ensure!(
            chunks_per_piece * total.div_ceil(piece_length) <= u64::from(u32::MAX),
            "torrent has too many chunks"
        );
        let multi = fields.files.is_some();
        let private = fields.private;
        let validated = fields.validate()?;
        let name = validated
            .name()
            .map(|name| name.into_owned())
            .unwrap_or_else(|| hash.clone());
        validate_component(&name)?;

        let mut files = Vec::new();
        let mut path_bytes = 0;
        for (engine_index, entry) in validated.iter_file_details_ext().enumerate() {
            let attrs = entry.details.attrs();
            if attrs.padding {
                continue;
            }
            ensure!(!attrs.symlink, "symbolic links are unsupported");
            let mut path = if multi { name.clone() } else { String::new() };
            for component in entry.details.filename.iter_components() {
                validate_component(&component)?;
                if !path.is_empty() {
                    path.push('/');
                }
                path.push_str(&component);
            }
            path_bytes += path.len();
            ensure!(
                path.len() <= 4096 && path_bytes <= MAX_META,
                "torrent paths are too long"
            );
            files.push(File {
                id: 0,
                path,
                length: entry.details.len,
                engine_index,
                offset: entry.offset,
            });
        }
        ensure!(!files.is_empty(), "torrent contains no playable files");
        files.sort_by(|a, b| natural_order(&a.path, &b.path));
        for (i, file) in files.iter_mut().enumerate() {
            file.id = i + 1;
        }

        Ok(Self {
            hash,
            name,
            files: files.into(),
            piece_length,
            total,
            trackers,
            peers: Vec::new(),
            private,
            bytes,
            info,
        })
    }

    pub fn file(&self, id: usize) -> Option<&File> {
        self.files.get(id.checked_sub(1)?)
    }

    pub fn info_bytes(&self) -> &[u8] {
        &self.bytes[self.info.clone()]
    }

    /// Keep the info dictionary byte-exact. Tracker policy can change without changing the hash.
    pub fn for_engine(&self, trackers: &[String]) -> Bytes {
        torrent_envelope(self.info_bytes(), trackers)
    }
}

/// Bound the work done by the recursive metainfo deserializer. Strings
/// (including the binary piece list) are skipped using their byte lengths.
fn check_structure(mut input: &[u8]) -> Result<()> {
    let mut depth = 0usize;
    let mut tokens = 0usize;
    ensure!(
        input.first() == Some(&b'd'),
        "expected a torrent dictionary"
    );
    while let Some((&tag, rest)) = input.split_first() {
        tokens += 1;
        let max_tokens = if crate::ROUTER_LITE { 32_768 } else { 500_000 };
        ensure!(tokens <= max_tokens, "too many metainfo elements");
        match tag {
            b'd' | b'l' => {
                depth += 1;
                ensure!(depth <= 48, "metainfo nested too deeply");
                input = rest;
            }
            b'e' => {
                depth = depth.checked_sub(1).context("unmatched metainfo end")?;
                ensure!(depth > 0 || rest.is_empty(), "trailing metainfo data");
                input = rest;
            }
            b'i' => {
                let end = rest
                    .iter()
                    .take(22)
                    .position(|&b| b == b'e')
                    .context("invalid metainfo integer")?;
                input = &rest[end + 1..];
            }
            b'0'..=b'9' => {
                let colon = input
                    .iter()
                    .take(10)
                    .position(|&b| b == b':')
                    .context("invalid metainfo string")?;
                let length = std::str::from_utf8(&input[..colon])?.parse::<usize>()?;
                input = input[colon + 1..]
                    .get(length..)
                    .context("truncated metainfo string")?;
            }
            _ => anyhow::bail!("invalid metainfo token"),
        }
    }
    ensure!(depth == 0, "truncated metainfo");
    Ok(())
}

pub fn torrent_envelope(info: &[u8], trackers: &[String]) -> Bytes {
    let mut buf = Vec::with_capacity(info.len() + 128);
    buf.push(b'd');
    if !trackers.is_empty() {
        buf.extend_from_slice(b"13:announce-listl");
        for tracker in trackers {
            buf.extend_from_slice(format!("l{}:", tracker.len()).as_bytes());
            buf.extend_from_slice(tracker.as_bytes());
            buf.push(b'e');
        }
        buf.push(b'e');
    }
    buf.extend_from_slice(b"4:info");
    buf.extend_from_slice(info);
    buf.push(b'e');
    buf.into()
}

fn validate_component(s: &str) -> Result<()> {
    ensure!(
        !matches!(s, "" | "." | "..")
            && s.len() <= 1024
            && !s.contains(['/', '\\'])
            && !s.chars().any(char::is_control),
        "invalid torrent filename"
    );
    Ok(())
}

pub fn natural_order(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    while let (Some(first), Some(second)) = (a.first(), b.first()) {
        match (first.is_ascii_digit(), second.is_ascii_digit()) {
            (true, false) => return Ordering::Less,
            (false, true) => return Ordering::Greater,
            (true, true) => {
                let left = a.iter().take_while(|c| c.is_ascii_digit()).count();
                let right = b.iter().take_while(|c| c.is_ascii_digit()).count();
                let digits = |s: &[u8]| s.iter().take_while(|c| **c == b'0').count();
                let x = &a[digits(&a[..left])..left];
                let y = &b[digits(&b[..right])..right];
                let order = x
                    .len()
                    .cmp(&y.len())
                    .then_with(|| x.cmp(y))
                    .then_with(|| a[..left].cmp(&b[..right]));
                if order != Ordering::Equal {
                    return order;
                }
                (a, b) = (&a[left..], &b[right..]);
            }
            _ if first != second => return first.cmp(second),
            _ => (a, b) = (&a[1..], &b[1..]),
        }
    }
    a.len().cmp(&b.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_ids_point_to_original_offsets() {
        let info = b"d5:filesld6:lengthi5e4:pathl7:E10.mkveed6:lengthi3e4:pathl6:E2.mkveee4:name4:Show12:piece lengthi16384e6:pieces20:12345678901234567890e";
        let data = Metadata::parse(torrent_envelope(info, &[])).unwrap();
        assert_eq!(data.file(1).unwrap().path, "Show/E2.mkv");
        assert_eq!(data.file(1).unwrap().offset, 5);
        assert_eq!(data.file(2).unwrap().engine_index, 0);
        assert!(data.file(0).is_none());
        let wrapped = data.for_engine(&["https://example.org/announce".into()]);
        let reparsed = Metadata::parse(wrapped).unwrap();
        assert_eq!(data.hash, reparsed.hash);
        assert_eq!(reparsed.trackers.len(), 1);
    }

    #[test]
    fn rejects_bad_geometry_and_paths() {
        for (length, piece, name) in [(0, 0, "x"), (1, 0, "x"), (20000, 1, "x"), (1, 16, "..")] {
            let info = format!(
                "d6:lengthi{length}e4:name{}:{name}12:piece lengthi{piece}e6:pieces20:12345678901234567890e",
                name.len()
            );
            assert!(Metadata::parse(torrent_envelope(info.as_bytes(), &[])).is_err());
        }
    }

    #[test]
    fn limits_nesting_without_interpreting_binary_strings() {
        assert!(check_structure(b"d3:key7:dddi3ee1:ni-5ee").is_ok());
        assert!(check_structure(b"d3:key999999999:xe").is_err());
        assert!(check_structure(b"d3:keyi0eele").is_err());
        assert!(check_structure(&[b'd'; 49]).is_err());
    }
}
