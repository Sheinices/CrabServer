use std::{
    collections::{HashMap, HashSet},
    fmt::Write,
    sync::LazyLock,
    time::Duration,
};

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use encoding_rs::{Encoding, WINDOWS_1251};
use regex::Regex;
use serde::Serialize;

use super::{
    ApiError, App, Result,
    media::{Params, check_size, file_id, mime},
};
use crate::{config::MIB, links::hash_id, metainfo::File};

static SEASON: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:s([0-9]{1,2})[ ._-]?e([0-9]{1,3})|(?:^|[^0-9a-z])([0-9]{1,2})x([0-9]{1,3})(?:[^0-9a-z]|$))").unwrap()
});
static NUMBERS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[0-9]+").unwrap());
static TAGS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\{[^}]*\}").unwrap());
static SRT_TIME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\d\d:\d\d:\d\d),(\d{3})").unwrap());

#[derive(Serialize, Debug)]
pub struct Track {
    pub index: usize,
    pub name: String,
    pub title: String,
    pub lang: &'static str,
    pub format: String,
    pub url: String,
}

fn stem(file: &File) -> &str {
    file.basename()
        .rsplit_once('.')
        .map_or(file.basename(), |pair| pair.0)
}

fn dir(file: &File) -> &str {
    file.path.rsplit_once('/').map_or("", |pair| pair.0)
}

fn related(a: &str, b: &str) -> bool {
    a.is_empty()
        || b.is_empty()
        || a == b
        || a.strip_prefix(b).is_some_and(|s| s.starts_with('/'))
        || b.strip_prefix(a).is_some_and(|s| s.starts_with('/'))
}

fn lang(path: &str) -> &'static str {
    let path = path.to_lowercase();
    for token in path.rsplit(|c: char| !c.is_alphabetic()) {
        match token {
            "ru" | "rus" | "russian" | "рус" | "русские" | "русский" => {
                return "ru";
            }
            "en" | "eng" | "english" | "англ" | "английский" | "английские" =>
            {
                return "en";
            }
            "ja" | "jpn" | "jap" | "japanese" | "японский" | "японские" => {
                return "ja";
            }
            "uk" | "ukr" | "украинский" | "українська" => return "uk",
            "de" | "deu" | "german" => return "de",
            "fr" | "fra" | "french" => return "fr",
            "es" | "spa" | "spanish" => return "es",
            _ => {}
        }
    }
    if path.chars().any(|c| ('\u{400}'..='\u{52f}').contains(&c)) {
        "ru"
    } else {
        "und"
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Episode(pub Option<u32>, pub u32);

impl Episode {
    fn matches(self, other: Self) -> bool {
        self.1 == other.1 && (self.0.is_none() || other.0.is_none() || self.0 == other.0)
    }
}

pub fn episode(name: &str) -> Option<Episode> {
    if let Some(fields) = SEASON.captures(name) {
        let start = if fields.get(1).is_some() { 1 } else { 3 };
        return Some(Episode(
            Some(fields[start].parse().ok()?),
            fields[start + 1].parse().ok()?,
        ));
    }
    let lower = name.to_lowercase();
    NUMBERS
        .find_iter(&lower)
        .filter_map(|number| {
            let before = &lower[..number.start()];
            let after = &lower[number.end()..];
            if number.len() > 3
                || before.ends_with(char::is_alphanumeric)
                || after.starts_with(char::is_alphanumeric)
                || before.ends_with("x.")
                || before.ends_with("h.")
                || before
                    .strip_suffix('.')
                    .is_some_and(|s| s.ends_with(|c: char| c.is_ascii_digit()))
                || after
                    .strip_prefix('.')
                    .is_some_and(|s| s.starts_with(|c: char| c.is_ascii_digit()))
            {
                return None;
            }
            Some(Episode(None, number.as_str().parse().ok()?))
        })
        .last()
}

fn label(dir: &str) -> String {
    let folder = dir
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .replace(['[', ']', '{', '}', '_'], " ");
    folder
        .split_whitespace()
        .filter(|word| {
            !matches!(
                word.trim_matches(['.', ',', ':', ';', '-'])
                    .to_lowercase()
                    .as_str(),
                "sub" | "subs" | "subtitle" | "subtitles" | "субтитры" | "субтитр"
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches([' ', '.', ',', ':', ';', '-'])
        .to_owned()
}

pub fn tracks(hash: &str, video: &File, files: &[File]) -> Vec<Track> {
    let mut video_dirs = HashSet::new();
    let mut audio_dirs = HashSet::new();
    let mut videos = Vec::new();
    for file in files {
        let kind = mime(file);
        if kind.starts_with("video/") {
            video_dirs.insert(dir(file));
            videos.push(stem(file));
        } else if kind.starts_with("audio/") {
            audio_dirs.insert(dir(file));
        }
    }
    let base = stem(video).to_lowercase();
    let unique = episode(&base).filter(|num| {
        videos
            .iter()
            .filter_map(|name| episode(name))
            .filter(|ep| num.matches(*ep))
            .count()
            == 1
    });
    let mut names = HashMap::new();
    let mut found = Vec::new();
    for file in files {
        let Some((_, ext)) = file.basename().rsplit_once('.') else {
            continue;
        };
        let format = ext.to_lowercase();
        if !matches!(format.as_str(), "srt" | "ssa" | "ass" | "vtt") || file.length > 2 * MIB {
            continue;
        }
        let folder = dir(file);
        if !related(folder, dir(video))
            || (audio_dirs.contains(folder) && !video_dirs.contains(folder))
        {
            continue;
        }
        if videos.len() > 1 {
            let other = stem(file).to_lowercase();
            let prefix = other.strip_prefix(&base).is_some_and(|suffix| {
                !suffix.starts_with(char::is_alphanumeric) || !base.ends_with(char::is_alphanumeric)
            });
            if !prefix
                && !unique
                    .zip(episode(&other))
                    .is_some_and(|(a, b)| a.matches(b))
            {
                continue;
            }
        }
        *names.entry(file.basename()).or_insert(0_u32) += 1;
        found.push((file, format));
    }
    let mut output: Vec<_> = found
        .into_iter()
        .map(|(file, format)| {
            let name = file.basename().to_owned();
            let folder = label(dir(file));
            let title = if names[name.as_str()] > 1 && !folder.is_empty() {
                format!("{folder} - {name}")
            } else {
                name.clone()
            };
            Track {
                index: file.id,
                name,
                title,
                lang: lang(&file.path),
                format,
                url: format!("/subs/{hash}/{}?track={}", video.id, file.id),
            }
        })
        .collect();
    output.sort_by(|a, b| a.lang.cmp(b.lang).then_with(|| a.title.cmp(&b.title)));
    output
}

pub async fn subtitles(
    State(app): State<App>,
    Path((hash, id)): Path<(String, String)>,
    Query(params): Query<Params>,
) -> Result<Response> {
    let hash = hash_id(&hash).map_err(ApiError::bad)?;
    let active = app
        .library
        .acquire(&hash)
        .await
        .map_err(|_| ApiError::missing())?;
    let meta = active.metadata().await.map_err(ApiError::timeout)?;
    let video = meta
        .file(file_id(&meta, Some(&id))?)
        .ok_or_else(ApiError::missing)?;
    if !mime(video).starts_with("video/") {
        return Err(ApiError::bad("file is not a video"));
    }
    let tracks = tracks(&hash, video, &meta.files);
    let Some(index) = params.get("track") else {
        return Ok(Json(tracks).into_response());
    };
    let index = index.parse::<usize>().map_err(ApiError::bad)?;
    let track = tracks
        .iter()
        .find(|t| t.index == index)
        .ok_or_else(ApiError::missing)?;
    let file = meta.file(index).ok_or_else(ApiError::missing)?;
    check_size(&app, file)?;
    let content_type = match params.get("format").map(|v| v.to_lowercase()).as_deref() {
        Some("original") => "text/plain",
        Some("vtt") | None => "text/vtt",
        _ => return Err(ApiError::bad("expected vtt or original")),
    };
    let charset = match params.get("encoding").map(|v| v.to_lowercase()).as_deref() {
        Some("windows-1251" | "cp1251" | "win1251" | "1251") => "windows-1251",
        Some("utf8" | "utf-8" | "") | None => "utf-8",
        _ => return Err(ApiError::bad("expected UTF-8 or Windows-1251")),
    };
    let live = app.library.start(&active).await.map_err(ApiError::busy)?;
    active.prepare_reader(&live, None);
    let mut reader = live
        .reader(file, 0, file.length)
        .await
        .map_err(ApiError::busy)?;
    let mut bytes = vec![0; file.length as usize];
    tokio::time::timeout(Duration::from_secs(60), async {
        let mut pos = 0;
        while pos < bytes.len() {
            pos += reader.read(&mut bytes[pos..]).await?;
        }
        Ok::<(), std::io::Error>(())
    })
    .await
    .map_err(ApiError::timeout)?
    .map_err(ApiError::timeout)?;
    let mut text = decode(&bytes);
    if content_type == "text/vtt" {
        text = to_vtt(&text, &track.format)?;
    }
    let output = if charset == "utf-8" {
        text.into_bytes()
    } else {
        WINDOWS_1251.encode(&text).0.into_owned()
    };
    Ok((
        [(
            header::CONTENT_TYPE,
            format!("{content_type}; charset={charset}"),
        )],
        output,
    )
        .into_response())
}

fn decode(bytes: &[u8]) -> String {
    if let Some((encoding, skip)) = Encoding::for_bom(bytes) {
        return encoding.decode(&bytes[skip..]).0.into_owned();
    }
    let mut good = 0;
    let mut bad = 0;
    for chunk in bytes.utf8_chunks() {
        good += chunk
            .valid()
            .as_bytes()
            .iter()
            .filter(|b| !b.is_ascii())
            .count();
        bad += chunk.invalid().len();
    }
    if bad * 10 <= good {
        String::from_utf8_lossy(bytes).into_owned()
    } else {
        WINDOWS_1251.decode(bytes).0.into_owned()
    }
}

fn to_vtt(text: &str, format: &str) -> Result<String> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    match format {
        "srt" => Ok(format!(
            "WEBVTT\n\n{}",
            SRT_TIME.replace_all(&text, "$1.$2")
        )),
        "vtt" if text.starts_with("WEBVTT") => Ok(text),
        "vtt" => Ok(format!("WEBVTT\n\n{text}")),
        "ass" | "ssa" => ass(&text),
        _ => Err(ApiError::bad("unsupported subtitle type")),
    }
}

fn timestamp(value: &str) -> Option<u64> {
    let (h, rest) = value.trim().split_once(':')?;
    let (m, rest) = rest.split_once(':')?;
    let (s, cs) = rest.split_once('.')?;
    let h = h.parse::<u16>().ok()? as u64;
    let m = m.parse::<u8>().ok()? as u64;
    let s = s.parse::<u8>().ok()? as u64;
    let cs = cs.parse::<u8>().ok()? as u64;
    (m < 60 && s < 60 && cs < 100).then_some(((h * 60 + m) * 60 + s) * 1000 + cs * 10)
}

fn fmt_time(ms: u64) -> String {
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        ms / 3600000,
        ms / 60000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

fn ass(text: &str) -> Result<String> {
    let mut events = false;
    let mut fields = Vec::new();
    let mut cues = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            events = line.eq_ignore_ascii_case("[Events]");
        }
        if !events {
            continue;
        }
        if let Some(format) = line.strip_prefix("Format:") {
            fields = format.split(',').take(64).map(str::trim).collect();
        }
        let Some(row) = line.strip_prefix("Dialogue:") else {
            continue;
        };
        let parts: Vec<_> = row.splitn(fields.len(), ',').collect();
        let field = |key| {
            fields
                .iter()
                .position(|v| v.eq_ignore_ascii_case(key))
                .and_then(|i| parts.get(i))
                .copied()
        };
        let (Some(start), Some(end), Some(value)) = (
            field("Start").and_then(timestamp),
            field("End").and_then(timestamp),
            field("Text"),
        ) else {
            continue;
        };
        if end <= start || value.contains(r"\p1") {
            continue;
        }
        let clean = TAGS
            .replace_all(value, "")
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace(r"\N", "\n")
            .replace(r"\n", "\n")
            .replace(r"\h", " ");
        let clean = clean
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if !clean.is_empty() {
            cues.push((start, end, clean));
        }
    }
    if cues.is_empty() {
        return Err(ApiError(
            StatusCode::UNPROCESSABLE_ENTITY,
            "no dialogue lines found".into(),
        ));
    }
    cues.sort_by_key(|cue| cue.0);
    let mut output = String::from("WEBVTT\n\n");
    for (start, end, text) in cues {
        let _ = writeln!(
            output,
            "{} --> {}\n{text}\n",
            fmt_time(start),
            fmt_time(end)
        );
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn russian_subtitles_and_ass_cues() {
        let text = "00:00:01,000 --> 00:00:02,100\r\nПривет!";
        let encoded = WINDOWS_1251.encode(text).0;
        assert_eq!(decode(&encoded), text);
        assert!(
            to_vtt(text, "srt")
                .unwrap()
                .contains("00:00:02.100\nПривет!")
        );
        let dialogue = "[Events]\nFormat: Layer, Start, End, Text\nDialogue: 0,0:01:23.45,0:01:25.89,{\\i1}A, B\\N<C>";
        assert_eq!(
            to_vtt(dialogue, "ass").unwrap(),
            "WEBVTT\n\n00:01:23.450 --> 00:01:25.890\nA, B\n&lt;C&gt;\n\n"
        );
    }

    #[test]
    fn episode_and_language_selection() {
        assert_eq!(episode("Show S02E03 1080p"), Some(Episode(Some(2), 3)));
        assert_eq!(
            episode("Title 100 - 02 [H.264] 5.1"),
            Some(Episode(None, 2))
        );
        let files = [
            "Show/S01E1.mkv",
            "Show/S01E10.mkv",
            "Show/Subs/rus/S01E1.srt",
            "Show/S01E10.eng.srt",
        ]
        .map(|name| File {
            path: name.into(),
            length: 1,
            offset: 0,
            id: 1,
            engine_index: 0,
        });
        let result = tracks("hash", &files[0], &files);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].lang, "ru");
    }
}
