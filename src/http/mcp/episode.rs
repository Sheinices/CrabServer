use std::{
    collections::HashSet,
    sync::{Arc, LazyLock},
};

use anyhow::Result;
use regex::Regex;
use serde_json::{Value, json};

use super::tools::{Args, category_matches};
use crate::{
    http::{media, playlist, subtitles},
    library::{Library, Status},
    metainfo::{File, Metadata},
};

static SEASON: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:season|сезон|s)[ _.-]*([0-9]{1,2})(?:\D|$)|(?:^|\D)([0-9]{1,2})[ _.-]*сезон",
    )
    .unwrap()
});
static EPISODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)(?:episode|эпизод|серия|e)[ _.-]*([0-9]{1,3})(?:\D|$)|(?:^|\D)([0-9]{1,3})[ _.-]*серия"
).unwrap()
});
static SAMPLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[\s/._-])(sample|trailer|preview|сэмпл|трейлер)(?:[\s/._-]|$)").unwrap()
});

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(super) struct Number {
    season: u32,
    episode: u32,
}

impl Number {
    pub fn attach(self, target: &mut Value) {
        let code = if self.season > 0 {
            format!("S{:02}E{:02}", self.season, self.episode)
        } else {
            format!("E{:02}", self.episode)
        };
        target["season"] = json!(self.season);
        target["episode"] = json!(self.episode);
        target["code"] = json!(code);
    }
}

fn capture(pattern: &Regex, path: &str) -> Option<u32> {
    let found = pattern.captures(path)?;
    found.get(1).or_else(|| found.get(2))?.as_str().parse().ok()
}

pub(super) fn parse(path: &str) -> Option<Number> {
    let name = path.rsplit('/').next()?;
    let stem = name.rsplit_once('.').map_or(name, |s| s.0);
    let fallback = subtitles::episode(stem);
    let season = fallback
        .and_then(|n| n.0)
        .or_else(|| capture(&SEASON, path))
        .unwrap_or_default();
    let episode = capture(&EPISODE, stem).or_else(|| fallback.map(|n| n.1))?;
    Some(Number { season, episode })
}

struct Candidate {
    hash: String,
    title: String,
    file: File,
    number: Option<Number>,
}

impl Candidate {
    fn key(&self) -> (Number, usize, &str) {
        let unknown = Number {
            season: u32::MAX,
            episode: 0,
        };
        (self.number.unwrap_or(unknown), self.file.id, &self.title)
    }
}

async fn files(library: &Library, item: &Status) -> Result<Option<Arc<[File]>>> {
    if let Some(files) = &item.file_stats {
        return Ok(Some(files.clone()));
    }
    if let Some(bytes) = library.store.blob(item.hash.clone()).await? {
        return Ok(Some(Metadata::parse(bytes)?.files));
    }
    Ok(None)
}

pub(super) async fn next(library: &Library, base: &str, args: &Args) -> Result<Value> {
    let category = args.category.as_deref().unwrap_or("tv");
    let query = args.query.trim().to_lowercase();
    let mut matched = 0;
    let mut remaining = 0;
    let mut next: Option<Candidate> = None;
    let mut last: Option<Candidate> = None;
    for item in library.list() {
        if let Some(hash) = &args.hash {
            if hash != &item.hash {
                continue;
            }
        } else if !(category_matches(&item.labels.category, category)
            || item.labels.category.is_empty() && !query.is_empty() && category != "uncategorized")
        {
            continue;
        }
        let Some(files) = files(library, &item).await? else {
            continue;
        };
        if !query.is_empty()
            && !item.labels.title.to_lowercase().contains(&query)
            && !item.hash.contains(&query)
            && !files
                .iter()
                .any(|file| file.path.to_lowercase().contains(&query))
        {
            continue;
        }
        matched += 1;
        let viewed: HashSet<_> = library
            .store
            .viewed(Some(&item.hash))?
            .into_iter()
            .map(|v| v.file_index as usize)
            .collect();
        for file in files.iter() {
            if !media::mime(file).starts_with("video/") || SAMPLE.is_match(&file.path) {
                continue;
            }
            let candidate = Candidate {
                hash: item.hash.clone(),
                title: item.labels.title.clone(),
                file: file.clone(),
                number: parse(&file.path),
            };
            if viewed.contains(&file.id) {
                if last.as_ref().is_none_or(|old| candidate.key() > old.key()) {
                    last = Some(candidate);
                }
            } else {
                remaining += 1;
                if next.as_ref().is_none_or(|old| candidate.key() < old.key()) {
                    next = Some(candidate);
                }
            }
        }
    }
    let mut result = json!({
        "caught_up": next.is_none(),
        "matched_torrents": matched,
        "remaining_unwatched": remaining,
    });
    if let Some(previous) = last {
        result["last_watched_path"] = json!(previous.file.path);
        result["last_watched_title"] = json!(previous.title);
        result["last_watched"] = json!({"parsed": previous.number.is_some()});
        if let Some(number) = previous.number {
            number.attach(&mut result["last_watched"])
        }
    }
    if let Some(candidate) = next {
        let hash = candidate.hash;
        let file = candidate.file;
        result["hash"] = json!(hash);
        result["show_title"] = json!(candidate.title);
        result["file_path"] = json!(file.path);
        result["file_index"] = json!(file.id);
        result["play_url"] = json!(playlist::url(base, &hash, &file));
        result["short_play_url"] = json!(format!("{base}/play/{hash}/{}", file.id));
        result["playlist_url"] = json!(format!("{base}/playlist?hash={hash}"));
        if let Some(number) = candidate.number {
            number.attach(&mut result);
        }
    } else if matched == 0 {
        result["message"] = json!("No matching torrents with metadata");
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_episodes() {
        for name in [
            "Series/S02E03.mkv",
            "Сериал/2 сезон/3 серия.mp4",
            "Season 2/Episode 03.mkv",
            "2x03.avi",
        ] {
            assert_eq!(
                parse(name),
                Some(Number {
                    season: 2,
                    episode: 3
                }),
                "{name}"
            );
        }
    }
}
