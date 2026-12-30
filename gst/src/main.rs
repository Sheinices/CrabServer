//! The server launches this binary with a private stdin pipe and a one-file
//! HTTP bridge. No user-provided URL, path or pipeline expression is accepted.

mod downmix;
mod hardware;
mod pipeline;
mod probe;
#[path = "../../src/http/hls/native/protocol.rs"]
mod protocol;
mod segment;
mod stream;
mod subtitles;
mod tone;

use std::io::{self, BufRead, Read};

use anyhow::{Context, Result, ensure};
use protocol::{Capabilities, Job, Request, VERSION};

fn installed(name: &str) -> bool {
    gst::ElementFactory::find(name).is_some()
}

fn handles(element: &str, caps: &gst::Caps) -> bool {
    gst::ElementFactory::find(element).is_some_and(|e| e.can_sink_any_caps(caps))
}

fn remux_supported(parser: &str, media_type: &str) -> bool {
    let caps = gst::Caps::builder(media_type).build();
    installed(parser) && handles("mp4mux", &caps)
}

fn transport_supported() -> bool {
    // The AAC copy path needs capssetter even when the muxer itself is present.
    let video = gst::Caps::builder("video/x-h264")
        .field("stream-format", "byte-stream")
        .field("alignment", "au")
        .build();
    let audio = gst::Caps::builder("audio/mpeg")
        .field("mpegversion", 4i32)
        .field("stream-format", "adts")
        .build();
    installed("capssetter") && handles("mpegtsmux", &video) && handles("mpegtsmux", &audio)
}

fn check() -> Result<()> {
    for name in [
        "souphttpsrc",
        "qtdemux",
        "matroskademux",
        "mp4mux",
        "multiqueue",
        "appsink",
        "identity",
        "h264parse",
        "aacparse",
        "audioconvert",
        "audioresample",
        "videoconvert",
        "videoscale",
        "decodebin",
    ] {
        ensure!(installed(name), "missing GStreamer element {name}");
    }
    ensure!(
        installed("avenc_aac") || installed("voaacenc"),
        "missing AAC encoder"
    );
    let hardware_encoders = hardware::available();
    let capabilities = Capabilities {
        protocol: VERSION,
        continuous: installed("appsrc"),
        continuous_remux: installed("appsrc"),
        ts_muxer: transport_supported(),
        version: gst::version_string().to_string(),
        videotoolbox: hardware_encoders.contains(&protocol::VideoMode::VideoToolbox),
        hardware_encoders,
        gpu_tone_mapping: tone::gpu_device(),
        videotoolbox_decode: installed("vtdec"),
        x264: installed("x264enc"),
        h264_remux: installed("h264timestamper"),
        h265_remux: installed("h265timestamper") && installed("h265parse"),
        av1_remux: remux_supported("av1parse", "video/x-av1"),
        vp9_remux: remux_supported("vp9parse", "video/x-vp9"),
        multichannel_aac: installed("avenc_aac"),
        downmix_compensation: true,
        max_video_height: 2160,
    };
    ensure!(
        capabilities.x264 || !capabilities.hardware_encoders.is_empty(),
        "missing H.264 encoder"
    );
    serde_json::to_writer(io::stdout().lock(), &capabilities)?;
    Ok(())
}

fn is_bridge(url: &str) -> bool {
    let Some((port, id)) = url
        .strip_prefix("http://127.0.0.1:")
        .and_then(|value| value.split_once('/'))
    else {
        return false;
    };
    port.parse::<u16>().is_ok_and(|n| n != 0)
        && id.len() == 32
        && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn main() -> Result<()> {
    gst::init()?;
    ensure!(
        gst::version() >= (1, 22, 0, 0),
        "GStreamer 1.22 or newer required"
    );
    if std::env::args().nth(1).as_deref() == Some("--check") {
        return check();
    }
    let mut input = io::stdin().lock();
    let mut line = Vec::new();
    (&mut input).take(8193).read_until(b'\n', &mut line)?;
    ensure!(line.len() <= 8192, "worker request too large");
    let request: Request = serde_json::from_slice(&line).context("invalid worker request")?;
    ensure!(request.protocol == VERSION, "incompatible worker protocol");
    ensure!(is_bridge(&request.url), "unexpected media source");
    let source = pipeline::Source {
        url: request.url,
        container: request.container,
    };
    match request.job {
        Job::Probe => probe::inspect(&source),
        Job::Segment(job) => segment::write(&source, &job),
        Job::Transcode(job) | Job::Remux(job) => stream::write(&source, &job, input),
        Job::Subtitles {
            index,
            ass,
            start_ns,
            stop_ns,
        } => subtitles::write(&source, index, ass, start_ns, stop_ns),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_single_local_media_resource_is_accepted() {
        let path = "41f71ac062a24adc8a304c9745d58b7e";
        assert!(is_bridge(&format!("http://127.0.0.1:8080/{path}")));
        assert!(!is_bridge(&format!("http://localhost:8080/{path}")));
        assert!(!is_bridge(&format!("http://127.0.0.1:8080/{path}?extra")));
        assert!(!is_bridge("http://127.0.0.1:8080/stream"));
        assert!(!is_bridge("file:///movie.mkv"));
    }
}
