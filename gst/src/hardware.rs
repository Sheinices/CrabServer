//! Only offer encoders that can actually produce an H.264 sample. A
//! registered plugin can still lack a GPU, a driver or device permissions.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use gst::{ClockTime, prelude::*};

use crate::{installed, pipeline::Pipeline, protocol::VideoMode};

const CANDIDATES: &[(VideoMode, &str)] = &[
    (VideoMode::VideoToolbox, "vtenc_h264_hw"),
    (VideoMode::Nvenc, "nvh264enc"),
    (VideoMode::Qsv, "qsvh264enc"),
    (VideoMode::Amf, "amfh264enc"),
    (VideoMode::Vaapi, "vah264enc"),
    (VideoMode::MediaFoundation, "mfh264enc"),
    (VideoMode::D3d12, "d3d12h264enc"),
];

/// All input values are validated before constructing a pipeline. Property
/// names and units vary by plugin, so each backend has its own fixed recipe.
pub fn encoder(mode: VideoMode, bitrate: u32) -> Result<String> {
    ensure!((100..=30_000).contains(&bitrate), "invalid encoder bitrate");
    let settings = match mode {
        VideoMode::VideoToolbox => {
            "vtenc_h264_hw realtime=true allow-frame-reordering=false max-keyframe-interval=250"
        }
        VideoMode::Nvenc => "nvh264enc gop-size=250 bframes=0 zerolatency=true rc-mode=cbr",
        VideoMode::Qsv => "qsvh264enc gop-size=250 b-frames=0 low-latency=true rate-control=cbr",
        VideoMode::Amf => {
            "amfh264enc gop-size=250 b-frames=0 usage=low-latency preset=speed rate-control=cbr"
        }
        VideoMode::Vaapi => "vah264enc key-int-max=250 b-frames=0 rate-control=cbr",
        VideoMode::MediaFoundation => {
            "d3d11upload ! d3d11convert ! video/x-raw(memory:D3D11Memory),format=NV12 ! mfh264enc gop-size=250 low-latency=true rc-mode=cbr"
        }
        VideoMode::D3d12 => "d3d12h264enc gop-size=250 rate-control=cbr",
        _ => bail!("not a hardware encoder"),
    };
    Ok(format!("{settings} bitrate={bitrate}"))
}

fn probe(mode: VideoMode, timeout: Duration) -> Result<()> {
    let encoder = encoder(mode, 4000)?;
    let spec = format!(
        "videotestsrc num-buffers=3 pattern=black ! \
         video/x-raw,format=NV12,width=1280,height=720,framerate=30/1 ! \
         {encoder} ! h264parse ! video/x-h264,stream-format=avc,alignment=au ! \
         appsink name=out max-buffers=3 sync=false"
    );
    let pipeline = Pipeline::build(&spec)?;
    let out = pipeline.output()?;
    pipeline.0.set_state(gst::State::Playing)?;
    let sample = out.try_pull_sample(ClockTime::from_mseconds(timeout.as_millis() as u64));
    pipeline.check()?;
    let sample = sample.context("no H.264 sample")?;
    ensure!(
        sample.buffer().is_some_and(|b| b.size() > 0),
        "empty H.264 sample"
    );
    Ok(())
}

pub fn available() -> Vec<VideoMode> {
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut modes = Vec::new();
    for &(mode, element) in CANDIDATES {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if !remaining.is_zero()
            && installed(element)
            && probe(mode, remaining.min(Duration::from_secs(1))).is_ok()
        {
            modes.push(mode);
        }
    }
    modes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_use_bounded_rates_and_match_their_plugin() -> Result<()> {
        for &(mode, plugin) in CANDIDATES {
            let pipeline = encoder(mode, 12_345)?;
            assert!(pipeline.split_whitespace().any(|token| token == plugin));
            assert!(pipeline.ends_with("bitrate=12345"));
            assert!(encoder(mode, 0).is_err());
            assert!(encoder(mode, 30_001).is_err());
        }
        assert!(encoder(VideoMode::CopyH265, 4000).is_err());
        assert!(encoder(VideoMode::X264, 4000).is_err());
        Ok(())
    }
}
