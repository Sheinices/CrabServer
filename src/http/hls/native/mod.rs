//! Native HLS processing is isolated in a short-lived Rust worker linked
//! against GStreamer. An installation without the runtime can still serve
//! the ordinary API and direct byte ranges.

mod index;
mod protocol;
mod stream;

pub(super) use protocol::AAC_RATES;
pub(super) use stream::Workers;

use std::{
    io::Read,
    path::{Path, PathBuf},
    process::{Child, Stdio},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use axum::body::Bytes;
use protocol::{
    Audio, Capabilities, Container, Job, Request, Segment, Transfer, VERSION, VideoMode,
};
use serde_json::Value;
use tempfile::NamedTempFile;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};

use super::{Active, ApiError, App, Config, File, Info, Session, fragment::Part, probe};
use crate::config::{Args, MIB};

pub(super) struct Worker {
    program: PathBuf,
    pub capabilities: Capabilities,
}

fn container(file: &File) -> Result<Container> {
    let path = Path::new(&file.path);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    match ext.to_ascii_lowercase().as_str() {
        "mkv" | "webm" | "mka" | "mk3d" => Ok(Container::Matroska),
        "mp4" | "mov" | "m4v" | "3gp" => Ok(Container::Mp4),
        "avi" => Ok(Container::Avi),
        _ => bail!("unsupported GStreamer container, use direct playback or --hls"),
    }
}

fn read_capabilities(mut child: Child) -> Result<Capabilities> {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "GStreamer worker self-check failed");
            let stdout = child.stdout.take().context("missing worker status")?;
            let caps: Capabilities = serde_json::from_reader(stdout.take(8192))?;
            ensure!(caps.protocol == VERSION, "incompatible GStreamer worker");
            return Ok(caps);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("GStreamer worker self-check timed out");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

impl Worker {
    pub fn path(&self) -> &Path {
        &self.program
    }

    pub fn new(args: &Args) -> Result<Self> {
        let path = match &args.gst_worker {
            Some(path) => path.clone(),
            None => std::env::current_exe()?
                .with_file_name(format!("crabserver-gst{}", std::env::consts::EXE_SUFFIX)),
        };
        let program = path
            .canonicalize()
            .context("--gst needs a sibling crabserver-gst or --gst-worker")?;
        let child = std::process::Command::new(&program)
            .arg("--check")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .context("cannot start GStreamer worker")?;
        let capabilities = read_capabilities(child)?;
        tracing::info!(
            version = %capabilities.version,
            encoders = ?capabilities.hardware_encoders,
            tone_mapping = ?capabilities.gpu_tone_mapping,
            "native HLS enabled"
        );
        Ok(Self {
            program,
            capabilities,
        })
    }

    fn command(&self, stdout: Stdio) -> Command {
        let mut cmd = Command::new(&self.program);
        cmd.kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(stdout)
            .stderr(Stdio::null())
            .env("no_proxy", "127.0.0.1")
            .env("NO_PROXY", "127.0.0.1");
        for key in ["http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY"] {
            cmd.env_remove(key);
        }
        cmd
    }

    async fn execute(&self, request: Request, file: Option<&NamedTempFile>) -> Result<Vec<u8>> {
        let stdout = match file {
            Some(output) => Stdio::from(output.reopen()?),
            None => Stdio::piped(),
        };
        let mut child = self.command(stdout).spawn()?;
        let data = serde_json::to_vec(&request)?;
        {
            let mut pipe = child.stdin.take().context("missing worker input")?;
            pipe.write_all(&data).await?;
        }
        let mut bytes = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            stdout.take(MIB + 1).read_to_end(&mut bytes).await?;
            ensure!(bytes.len() as u64 <= MIB, "GStreamer response too large");
        }
        ensure!(
            child.wait().await?.success(),
            "GStreamer could not process this stream"
        );
        Ok(bytes)
    }

    pub async fn inspect(
        &self,
        app: &App,
        active: &Arc<Active>,
        file: &File,
    ) -> super::Result<Info> {
        let container = container(file).map_err(ApiError::bad)?;
        let bridge = probe::Input::open(app, active.clone(), file, None).await?;
        let bytes = self
            .execute(
                Request {
                    protocol: VERSION,
                    url: bridge.url.clone(),
                    container,
                    job: Job::Probe,
                },
                None,
            )
            .await
            .map_err(ApiError::busy)?;
        let result: Value = serde_json::from_slice(&bytes).map_err(ApiError::bad)?;
        let mut info = Info::parse(&result, file.length).map_err(ApiError::bad)?;
        if matches!(info.video().codec.as_str(), "h264" | "hevc" | "av1" | "vp9") {
            info.keyframes = index::keyframes(&bridge.url, container, file.length)
                .await
                .map_err(|_| ApiError::timeout("could not read video index, retry playback"))?;
        }
        Ok(info)
    }

    pub fn plan(&self, info: &Info, config: &Config) -> Result<Plan> {
        let caps = &self.capabilities;
        let tone_map = match (config.hdr_to_sdr, info.video().video_transfer) {
            (true, "pq") => Some(Transfer::Pq),
            (true, "hlg") => Some(Transfer::Hlg),
            _ => None,
        };
        let avi = info.container == "avi";
        ensure!(
            !avi || config.transcode_avi,
            "AVI requires H.264 conversion or direct playback"
        );
        ensure!(
            avi || info.video().codec != "vp8" || config.transcode_vp8,
            "VP8 requires H.264 conversion or direct playback"
        );
        let copy = match info.video().codec.as_str() {
            "h264" if !config.transcode_h264 && caps.h264_remux => Some(VideoMode::CopyH264),
            "hevc" if !config.transcode_h265 && caps.h265_remux => Some(VideoMode::CopyH265),
            "av1" if !config.transcode_av1 && caps.av1_remux => Some(VideoMode::CopyAv1),
            "vp9" if !config.transcode_vp9 && caps.vp9_remux => Some(VideoMode::CopyVp9),
            _ => None,
        };
        if !avi
            && tone_map.is_none()
            && let Some(mode) = copy
            && let Some(boundaries) = index::timeline(info, config)
        {
            return Ok(Plan {
                mode,
                tone_map,
                boundaries,
                fallback: OnceLock::new(),
                gpu_tone_mapping: false,
                transport_stream: transport_stream(config, caps, Some(mode)),
            });
        }
        let mode = encoder(caps, config).context("no compatible H.264 encoder")?;
        Ok(Plan {
            mode,
            tone_map,
            boundaries: Vec::new(),
            fallback: OnceLock::new(),
            gpu_tone_mapping: config.use_gpu
                && config.gpu_tone_mapping
                && tone_map.is_some()
                && caps.gpu_tone_mapping.is_some(),
            transport_stream: transport_stream(config, caps, None),
        })
    }

    async fn single(&self, url: &str, session: &Session, n: u32) -> Result<Part> {
        let plan = session.native.as_ref().context("missing GStreamer plan")?;
        let output = NamedTempFile::new()?;
        let job = plan.job(session, n);
        let start = plan.presentation_start(job.start_ns);
        let transport = plan.transport_stream;
        let has_audio = session.info.audio_count() > 0;
        self.execute(
            Request {
                protocol: VERSION,
                url: url.into(),
                container: container(&session.file)?,
                job: Job::Segment(job),
            },
            Some(&output),
        )
        .await?;
        tokio::task::spawn_blocking(move || {
            if transport {
                Part::transport_stream(output, n, has_audio)
            } else {
                Part::gstreamer(output, n, start)
            }
        })
        .await?
    }

    pub async fn captions(
        &self,
        url: &str,
        session: &Session,
        index: usize,
        start: u32,
        seconds: u32,
    ) -> Result<Bytes> {
        let track = session
            .info
            .subtitles()
            .find(|t| t.index == index)
            .context("missing subtitles")?;
        let bytes = self
            .execute(
                Request {
                    protocol: VERSION,
                    url: url.into(),
                    container: container(&session.file)?,
                    job: Job::Subtitles {
                        index,
                        ass: matches!(track.codec.as_str(), "ass" | "ssa"),
                        start_ns: u64::from(start) * 1_000_000_000,
                        stop_ns: (u64::from(start + seconds) * 1_000_000_000)
                            .min(session.info.duration_ns),
                    },
                },
                None,
            )
            .await?;
        ensure!(bytes.starts_with(b"WEBVTT"), "invalid WebVTT output");
        Ok(Bytes::from(bytes))
    }
}

fn encoder(caps: &Capabilities, config: &Config) -> Option<VideoMode> {
    if config.use_gpu && config.hardware_acceleration {
        if let Some(&mode) = caps
            .hardware_encoders
            .iter()
            .find(|mode| !mode.is_copy() && **mode != VideoMode::X264)
        {
            return Some(mode);
        }
        // Older protocol-2 workers expose only the VideoToolbox flag.
        if caps.videotoolbox {
            return Some(VideoMode::VideoToolbox);
        }
    }
    caps.x264.then_some(VideoMode::X264)
}

// H.264, copied or encoded, can be delivered as MPEG-TS. The native HLS
// players of Samsung Tizen seek only in transport streams.
fn transport_stream(config: &Config, caps: &Capabilities, copied: Option<VideoMode>) -> bool {
    config.mpeg_ts && caps.ts_muxer && copied.is_none_or(|mode| mode == VideoMode::CopyH264)
}

pub(super) struct Plan {
    mode: VideoMode,
    fallback: OnceLock<VideoMode>,
    gpu_tone_mapping: bool,
    tone_map: Option<Transfer>,
    pub boundaries: Vec<u64>,
    pub transport_stream: bool,
}

impl Plan {
    pub(super) fn use_software(&self) -> bool {
        !self.mode.is_copy()
            && self.mode != VideoMode::X264
            && self.fallback.set(VideoMode::X264).is_ok()
    }

    fn selected(&self) -> VideoMode {
        self.fallback.get().copied().unwrap_or(self.mode)
    }

    fn presentation_start(&self, start_ns: u64) -> u64 {
        // Copied B frames need decode timestamps before the first displayed
        // picture. Use the same origin for both tracks and all worker modes.
        if self.mode.is_copy() {
            start_ns + 1_000_000_000
        } else {
            start_ns
        }
    }

    /// Movie time zero on the 90 kHz clock used by WebVTT. mpegtsmux adds
    /// its one-hour CLOCK_BASE to the running time supplied by the worker.
    pub(super) fn subtitle_origin(&self) -> u64 {
        if self.transport_stream {
            (3600 + protocol::TS_LEAD_SECONDS) * 90_000
        } else {
            self.presentation_start(0) * 90_000 / 1_000_000_000
        }
    }

    pub fn tone_mapping(&self) -> Option<&'static str> {
        self.tone_map.map(|input| match input {
            Transfer::Pq => "pq-to-bt709",
            Transfer::Hlg => "hlg-to-bt709",
        })
    }

    pub fn description(&self) -> &'static str {
        match self.selected() {
            VideoMode::CopyH264 => "copy-h264",
            VideoMode::CopyH265 => "copy-h265",
            VideoMode::CopyAv1 => "copy-av1",
            VideoMode::CopyVp9 => "copy-vp9",
            VideoMode::VideoToolbox => "videotoolbox",
            VideoMode::Nvenc => "nvenc",
            VideoMode::Qsv => "qsv",
            VideoMode::Amf => "amf",
            VideoMode::Vaapi => "vaapi",
            VideoMode::MediaFoundation => "media-foundation",
            VideoMode::D3d12 => "d3d12",
            VideoMode::X264 => "x264",
        }
    }

    fn job(&self, session: &Session, n: u32) -> Segment {
        let config = &session.config;
        let video = session.info.video();
        let height = f64::from(config.max_video_height);
        let scale = (height * 16.0 / 9.0 / video.width.max(1) as f64)
            .min(height / video.height.max(1) as f64)
            .min(1.0);
        let scaled = |value: u64| (((value as f64 * scale) as u32) & !1).max(2);
        let audio = session
            .info
            .tracks
            .iter()
            .filter(|t| t.r#type == "audio")
            .nth(session.audio)
            .map(|track| {
                let channels = match config.channels {
                    0 if track.channels > 0 => track.channels.min(8) as u32,
                    0 => 2,
                    value => value,
                };
                let rate = session.sample_rate();
                Audio {
                    index: track.index,
                    copy: track.codec == "aac"
                        && track.profile == "lc"
                        && track.channels == u64::from(channels)
                        && track.rate == u64::from(rate),
                    channels,
                    // Keep "match source" neutral even when the probe has
                    // no channel count and the encoder falls back to stereo.
                    downmix_compensation: config.downmix_compensation
                        && matches!(config.channels, 1 | 2)
                        && !matches!(track.channels, 1 | 2),
                    rate,
                    bitrate: config.audio_bitrate * if channels > 2 { 2000 } else { 1000 },
                }
            });
        Segment {
            start_ns: session.start_ns(n),
            stop_ns: session.start_ns(n + 1),
            video_index: video.index,
            source_pixels: video.width.saturating_mul(video.height),
            video_codec: video.codec.clone(),
            video_mode: self.selected(),
            hardware_decoding: config.use_gpu
                && config.hardware_decoding
                && self.fallback.get().is_none(),
            gpu_tone_mapping: self.gpu_tone_mapping && self.fallback.get().is_none(),
            tone_map: self.tone_map,
            video_bitrate: config.video_bitrate,
            ultrafast: config.x264_ultrafast,
            width: scaled(video.width),
            height: scaled(video.height),
            audio,
            transport_stream: self.transport_stream,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn selects_only_tested_encoders_and_honors_opt_out() -> Result<()> {
        let mut caps: Capabilities = serde_json::from_value(json!({
            "protocol": 2, "version": "fixture",
            "x264": true, "videotoolbox": true, "videotoolbox_decode": true,
            "h264_remux": true, "h265_remux": true
        }))?;
        let mut config = Config::default();
        assert_eq!(encoder(&caps, &config), Some(VideoMode::VideoToolbox));
        caps.videotoolbox = false;
        assert_eq!(encoder(&caps, &config), Some(VideoMode::X264));
        for mode in [
            VideoMode::Nvenc,
            VideoMode::Qsv,
            VideoMode::Amf,
            VideoMode::Vaapi,
            VideoMode::MediaFoundation,
            VideoMode::D3d12,
        ] {
            caps.hardware_encoders = vec![VideoMode::CopyH265, mode];
            assert_eq!(encoder(&caps, &config), Some(mode));
        }
        config.hardware_acceleration = false;
        assert_eq!(encoder(&caps, &config), Some(VideoMode::X264));
        config.hardware_acceleration = true;
        config.use_gpu = false;
        assert_eq!(encoder(&caps, &config), Some(VideoMode::X264));
        caps.x264 = false;
        assert_eq!(encoder(&caps, &config), None);
        Ok(())
    }

    #[test]
    fn fallback_is_sticky_and_never_converts_a_copy_stream() -> Result<()> {
        let mut plan = Plan {
            mode: VideoMode::CopyH265,
            fallback: OnceLock::new(),
            gpu_tone_mapping: false,
            tone_map: None,
            boundaries: Vec::new(),
            transport_stream: false,
        };
        assert!(!plan.use_software());
        assert_eq!(plan.description(), "copy-h265");
        plan.mode = VideoMode::Qsv;
        assert!(plan.use_software());
        assert_eq!(plan.description(), "x264");
        assert!(!plan.use_software());
        Ok(())
    }

    #[test]
    fn transport_stream_needs_the_muxer_and_h264() -> Result<()> {
        let mut caps: Capabilities = serde_json::from_value(json!({
            "protocol": 2, "version": "fixture",
            "x264": true, "videotoolbox": false, "videotoolbox_decode": false,
            "h264_remux": true, "h265_remux": true
        }))?;
        let mut config = Config::default();
        assert!(config.mpeg_ts);
        assert!(!transport_stream(&config, &caps, None));
        caps.ts_muxer = true;
        assert!(transport_stream(&config, &caps, None));
        assert!(transport_stream(&config, &caps, Some(VideoMode::CopyH264)));
        assert!(!transport_stream(&config, &caps, Some(VideoMode::CopyH265)));
        config.mpeg_ts = false;
        assert!(!transport_stream(&config, &caps, None));
        Ok(())
    }
}
