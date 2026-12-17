use std::collections::HashMap;

use anyhow::ensure;
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct Info {
    #[serde(rename = "DurationNS")]
    pub duration_ns: u64,
    pub file_size: u64,
    pub container: String,
    pub container_caps_name: String,
    pub tracks: Vec<Track>,
    #[serde(skip)]
    pub keyframes: Vec<u64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct Track {
    pub index: usize,
    pub pad_name: String,
    pub r#type: String,
    pub codec: String,
    pub caps_name: String,
    pub title: String,
    pub language: String,
    pub width: u64,
    pub height: u64,
    pub channels: u64,
    pub rate: u64,
    pub frame_rate_num: u32,
    pub frame_rate_den: u32,
    pub transfer: String,
    pub primaries: String,
    pub matrix: String,
    pub bit_depth: u64,
    pub video_transfer: &'static str,
    pub is_dolby_vision: bool,
    #[serde(skip)]
    pub profile: String,
}

fn caps(kind: &str, codec: &str) -> String {
    match (kind, codec) {
        ("video", "hevc") => "video/x-h265".into(),
        ("video", "mpeg4" | "mpeg2video" | "mpeg1video") => "video/mpeg".into(),
        ("audio", "aac" | "mp3" | "mp2") => "audio/mpeg".into(),
        ("subtitle", "ass" | "ssa") => format!("application/x-{codec}"),
        ("subtitle", "subrip" | "mov_text" | "webvtt") => "text/x-raw".into(),
        _ => format!("{kind}/x-{codec}"),
    }
}

fn text(field: &Value) -> &str {
    let value = field.as_str().unwrap_or_default();
    &value[..value.floor_char_boundary(512)]
}

fn number(field: &Value) -> u64 {
    field
        .as_u64()
        .unwrap_or_else(|| text(field).parse().unwrap_or(0))
}

impl Info {
    pub fn parse(json: &Value, size: u64) -> anyhow::Result<Self> {
        let fmt = &json["format"];
        let duration = text(&fmt["duration"]).parse::<f64>()?;
        ensure!(
            duration > 0.0 && duration <= 86_400.0,
            "invalid or unavailable VOD duration"
        );
        let mut next = HashMap::<&str, usize>::new();
        let mut tracks = Vec::new();
        for stream in json["streams"].as_array().into_iter().flatten().take(128) {
            let kind = text(&stream["codec_type"]);
            if !matches!(kind, "audio" | "video" | "subtitle") {
                continue;
            }
            let index = *next.entry(kind).or_default();
            *next.get_mut(kind).unwrap() += 1;
            if number(&stream["disposition"]["attached_pic"]) == 1 {
                continue;
            }
            let codec = text(&stream["codec_name"]);
            let index = stream["pad_id"].as_u64().map_or(index, |id| id as usize);
            ensure!(index < 128, "invalid track index");
            let (num, den) = text(&stream["avg_frame_rate"])
                .split_once('/')
                .unwrap_or(("0", "1"));
            let transfer = text(&stream["color_transfer"]);
            let rate = if kind == "audio" {
                number(&stream["sample_rate"])
            } else {
                0
            };
            tracks.push(Track {
                index,
                pad_name: format!("{kind}_{index}"),
                r#type: kind.into(),
                codec: codec.into(),
                profile: text(&stream["profile"]).to_owned(),
                caps_name: caps(kind, codec),
                title: text(&stream["tags"]["title"]).into(),
                language: text(&stream["tags"]["language"]).into(),
                width: number(&stream["width"]),
                height: number(&stream["height"]),
                channels: number(&stream["channels"]),
                rate,
                frame_rate_num: num.parse().unwrap_or(0),
                frame_rate_den: den.parse::<u32>().unwrap_or(1).max(1),
                transfer: transfer.into(),
                primaries: text(&stream["color_primaries"]).into(),
                matrix: text(&stream["color_space"]).into(),
                bit_depth: number(&stream["bits_per_raw_sample"])
                    .max(number(&stream["bits_per_sample"])),
                video_transfer: match transfer {
                    "smpte2084" => "pq",
                    "arib-std-b67" => "hlg",
                    _ => "sdr",
                },
                is_dolby_vision: stream["side_data_list"]
                    .as_array()
                    .is_some_and(|sides| sides.iter().any(|side| side.get("dv_profile").is_some())),
            });
        }
        ensure!(
            tracks.iter().any(|track| track.r#type == "video"),
            "no video stream"
        );
        let container = text(&fmt["format_name"]);
        let container_caps_name = if container.contains("matroska") {
            "video/x-matroska"
        } else if container.contains("mp4") {
            "video/quicktime"
        } else {
            container
        };
        Ok(Self {
            duration_ns: (duration * 1_000_000_000.0).round() as u64,
            file_size: size,
            container: container.into(),
            container_caps_name: container_caps_name.into(),
            tracks,
            keyframes: Vec::new(),
        })
    }

    pub fn video(&self) -> &Track {
        self.tracks.iter().find(|t| t.r#type == "video").unwrap()
    }

    pub fn audio_count(&self) -> usize {
        self.tracks.iter().filter(|t| t.r#type == "audio").count()
    }

    pub fn subtitles(&self) -> impl Iterator<Item = &Track> {
        self.tracks.iter().filter(|t| {
            t.r#type == "subtitle"
                && matches!(
                    t.codec.as_str(),
                    "subrip" | "ssa" | "ass" | "webvtt" | "mov_text"
                )
        })
    }
}
