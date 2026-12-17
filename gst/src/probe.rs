use std::io;

use anyhow::{Context, Result, ensure};
use gst::{ClockTime, prelude::*};
use serde_json::{Value, json};

use crate::{
    pipeline::{Pipeline, Source},
    protocol::Container,
};

fn codec(caps: &gst::StructureRef) -> &str {
    let name = caps.name().as_str();
    let version = caps.get::<i32>("mpegversion").unwrap_or(0);
    match name {
        "video/x-h265" => "hevc",
        "video/mpeg" if version == 4 => "mpeg4",
        "video/mpeg" if version == 2 => "mpeg2video",
        "video/x-divx" | "video/x-xvid" => "mpeg4",
        "audio/mpeg" if version == 4 => "aac",
        "audio/mpeg" if version == 1 => "mp3",
        "text/x-raw" => "subrip",
        _ => name.split_once("/x-").map_or(name, |(_, codec)| codec),
    }
}

// Use the ISO 639-2 values exposed to existing MatriX clients for common tracks.
fn language(code: &str) -> &str {
    match code {
        "ru" => "rus",
        "en" => "eng",
        "uk" => "ukr",
        "be" => "bel",
        "kk" => "kaz",
        "de" => "deu",
        "fr" => "fra",
        "es" => "spa",
        "it" => "ita",
        "ja" => "jpn",
        "zh" => "zho",
        "ko" => "kor",
        _ => code,
    }
}

fn short(value: &str) -> &str {
    &value[..value.floor_char_boundary(512)]
}

// Some Matroska muxers double the container sampling frequency to allow
// for SBR. Prefer the rate from AudioSpecificConfig when the stream is LC.
fn aac_lc_rate(caps: &gst::StructureRef) -> Option<i32> {
    let data = caps.get::<gst::Buffer>("codec_data").ok()?;
    let bytes = data.map_readable().ok()?;
    let [first, second, ..] = bytes.as_slice() else {
        return None;
    };
    if first >> 3 != 2 {
        return None;
    }
    let index = ((first & 7) << 1) | (second >> 7);
    const RATES: [i32; 13] = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    RATES.get(usize::from(index)).copied()
}

// A Matroska or MP4 track can omit the transfer while its bitstream has
// complete video usability information. Feed only the first packet to a
// known parser. This does not start a decoder or reopen the torrent.
fn parse_video(sample: &gst::SampleRef) -> Option<gst::Caps> {
    let mut caps = sample.caps()?.to_owned();
    let input_caps = caps.make_mut().structure_mut(0)?;
    let parser = match input_caps.name().as_str() {
        "video/x-h264" => "h264parse",
        "video/x-h265" => "h265parse",
        _ => return None,
    };
    input_caps.remove_field("colorimetry");
    let first = sample.buffer()?;
    if first.size() > 8 * 1024 * 1024 {
        return None;
    }
    let spec = format!(
        "appsrc name=packet format=time ! {parser} disable-passthrough=true ! \
         appsink name=out sync=false max-buffers=1"
    );
    let graph = gst::parse::launch(&spec).ok()?.downcast().ok()?;
    let pipeline = Pipeline(graph);
    let input = pipeline
        .element("packet")
        .ok()?
        .downcast::<gst_app::AppSrc>()
        .ok()?;
    input.set_caps(Some(&caps));
    pipeline.0.set_state(gst::State::Playing).ok()?;
    input.push_buffer(first.to_owned()).ok()?;
    input.end_of_stream().ok()?;
    let output = pipeline.output().ok()?;
    let frame = output.try_pull_sample(ClockTime::from_seconds(1))?;
    Some(frame.caps()?.to_owned())
}

fn transfer(color: &str) -> &str {
    // GstVideoColorimetry can be a named preset or range:matrix:transfer:primaries.
    let id = color.split(':').nth(2);
    match (color, id) {
        ("bt2100-pq", _) | (_, Some("14")) => "smpte2084",
        ("bt2100-hlg", _) | (_, Some("15")) => "arib-std-b67",
        (_, Some("0")) => "",
        _ => color,
    }
}

fn describe(pad: &gst::Pad, parsed: Option<&gst::Caps>) -> Option<(u8, usize, Value)> {
    let pad_name = pad.name();
    let (kind, id) = pad_name.split_once('_')?;
    let rank = match kind {
        "video" => 0,
        "audio" => 1,
        "subtitle" => 2,
        _ => return None,
    };
    let id = id.parse().ok()?;
    let caps = pad.current_caps()?;
    let caps = caps.structure(0)?;
    let mut title = String::new();
    let mut lang = String::new();
    for index in 0..16 {
        let Some(event) = pad.sticky_event::<gst::event::Tag>(index) else {
            break;
        };
        let tags = event.tag();
        if let Some(value) = tags.get::<gst::tags::Title>() {
            title = short(value.get()).to_owned();
        }
        if let Some(value) = tags.get::<gst::tags::LanguageCode>() {
            lang = language(short(value.get())).to_owned();
        }
    }
    let field = |key| caps.get::<i32>(key).unwrap_or_default();
    let string = |key| caps.get::<&str>(key).unwrap_or_default();
    let fps = caps
        .get::<gst::Fraction>("framerate")
        .unwrap_or(gst::Fraction::new(0, 1));
    let parsed = parsed
        .filter(|_| kind == "video" && id == 0)
        .and_then(|caps| caps.structure(0));
    let mut signal = transfer(string("colorimetry"));
    if signal.is_empty()
        && let Some(color) = parsed.and_then(|caps| caps.get::<&str>("colorimetry").ok())
    {
        signal = transfer(color);
    }
    let hdr = matches!(signal, "smpte2084" | "arib-std-b67");
    let depth = parsed
        .unwrap_or(caps)
        .get::<u32>("bit-depth-luma")
        .unwrap_or_default();
    let rate = if codec(caps) == "aac" && string("profile") == "lc" {
        aac_lc_rate(caps).unwrap_or_else(|| field("rate"))
    } else {
        field("rate")
    };
    let stream = json!({
        "codec_type": kind,
        "codec_name": codec(caps),
        "pad_id": id,
        "pad_name": pad_name.as_str(),
        "caps": caps.name().as_str(),
        "tags": {"title": title, "language": lang},
        "width": field("width"),
        "height": field("height"),
        "channels": field("channels"),
        "sample_rate": rate,
        "avg_frame_rate": format!("{}/{}", fps.numer(), fps.denom()),
        "color_transfer": short(signal),
        "color_primaries": if hdr { "bt2020" } else { "" },
        "color_space": if hdr { "bt2020nc" } else { "" },
        "bits_per_raw_sample": depth,
        "profile": short(string("profile")),
    });
    Some((rank, id, stream))
}

pub fn inspect(source: &Source) -> Result<()> {
    // Pre-roll the first video packet only. Tags and caps arrive on the
    // demuxer's pads even when the corresponding decoder is not installed.
    // MP4 can start with several decode-only buffers before pre-roll.
    // A one-buffer application sink would block the demuxer at that point.
    let pipeline = source.pipeline("d.video_0 ! fakesink name=video sync=false")?;
    pipeline.pause()?;
    let parsed = pipeline
        .element("video")?
        .property::<Option<gst::Sample>>("last-sample")
        .and_then(|sample| parse_video(&sample));
    let demux = pipeline.element("d")?;
    let duration = demux
        .query_duration::<ClockTime>()
        .or_else(|| pipeline.0.query_duration::<ClockTime>())
        .context("missing media duration")?;
    let pads = demux.src_pads();
    ensure!(pads.len() <= 128, "too many tracks");
    let mut tracks: Vec<_> = pads
        .iter()
        .filter_map(|pad| describe(pad, parsed.as_ref()))
        .collect();
    tracks.sort_by_key(|(kind, index, _)| (*kind, *index));
    ensure!(
        tracks.first().is_some_and(|(kind, _, _)| *kind == 0),
        "missing video stream"
    );
    let streams: Vec<_> = tracks.into_iter().map(|(_, _, track)| track).collect();
    let container = match source.container {
        Container::Matroska => "matroska,webm",
        Container::Mp4 => "mov,mp4,m4a,3gp,3g2,mj2",
        Container::Avi => "avi",
    };
    let info = json!({
        "format": {
            "duration": format!("{}.{:09}", duration.seconds(), duration.nseconds() % 1_000_000_000),
            "format_name": container
        },
        "streams": streams,
    });
    serde_json::to_writer(io::stdout().lock(), &info)?;
    Ok(())
}
