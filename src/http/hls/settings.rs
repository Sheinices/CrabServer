use std::process::Command;

use anyhow::{Context, ensure};
use axum::{Extension, Json, body::Bytes, extract::State, http::StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{ApiError, App, Result, service};
use crate::http::{decode, security::Access, waf::Action};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Source {
    #[default]
    Stream,
    Play,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, rename_all = "PascalCase")]
pub(super) struct Config {
    pub source: Source,
    pub max_tasks: usize,
    pub inactive_minutes: u32,
    pub segment_seconds: u32,
    pub segment_diff: u32,
    pub subtitles: bool,
    #[serde(rename = "AACBitrateKbps")]
    pub audio_bitrate: u32,
    #[serde(rename = "AACChannels")]
    pub channels: u32,
    pub downmix_compensation: bool,
    #[serde(rename = "AACSamplerate")]
    pub sample_rate: u32,
    pub video_bitrate: u32,
    pub max_video_height: u32,
    pub x264_ultrafast: bool,
    #[serde(rename = "TranscodeH264")]
    pub transcode_h264: bool,
    #[serde(rename = "TranscodeH265")]
    pub transcode_h265: bool,
    #[serde(rename = "TranscodeAV1")]
    pub transcode_av1: bool,
    #[serde(rename = "TranscodeVP9")]
    pub transcode_vp9: bool,
    #[serde(rename = "TranscodeVP8")]
    pub transcode_vp8: bool,
    #[serde(rename = "TranscodeAVI")]
    pub transcode_avi: bool,
    #[serde(rename = "HDRToSDR")]
    pub hdr_to_sdr: bool,
    #[serde(rename = "GPUToneMapping")]
    pub gpu_tone_mapping: bool,
    pub hardware_acceleration: bool,
    pub hardware_decoding: bool,
    #[serde(rename = "UseGPU")]
    pub use_gpu: bool,
    /// MPEG-TS segments for H.264 video.
    #[serde(rename = "MpegTS")]
    pub mpeg_ts: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            source: Source::Stream,
            max_tasks: 4,
            inactive_minutes: 5,
            segment_seconds: 6,
            segment_diff: 20,
            subtitles: true,
            audio_bitrate: 192,
            channels: 2,
            downmix_compensation: true,
            sample_rate: 48000,
            video_bitrate: 6000,
            max_video_height: 1080,
            x264_ultrafast: true,
            transcode_h264: false,
            // Preserve HEVC including UHD and HDR on compatible players.
            transcode_h265: false,
            transcode_av1: false,
            transcode_vp9: true,
            // VP8 and AVI require conversion for our fragmented MP4 output.
            transcode_vp8: true,
            transcode_avi: true,
            hdr_to_sdr: false,
            gpu_tone_mapping: false,
            hardware_acceleration: true,
            // VideoToolbox retains extra high-resolution decode surfaces.
            // Keep hardware decoding a separate, opt-in speed/memory tradeoff.
            hardware_decoding: false,
            use_gpu: true,
            // Native HLS players of Samsung Tizen seek only in transport
            // streams, so prefer them for H.264.
            mpeg_ts: true,
        }
    }
}

impl Config {
    pub fn session_limit(&self) -> usize {
        // PRISMA uses 0 to remove the user-defined limit. Keep the server
        // ceiling on cached fragments and concurrent session state.
        if self.max_tasks == 0 {
            8
        } else {
            self.max_tasks
        }
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        ensure!(self.max_tasks <= 8, "MaxTasks must be 0..8");
        ensure!(
            (1..=60).contains(&self.inactive_minutes),
            "InactiveMinutes must be 1..60"
        );
        ensure!(
            (1..=10).contains(&self.segment_seconds),
            "SegmentSeconds must be 1..10"
        );
        ensure!(self.segment_diff <= 120, "SegmentDiff must be 0..120");
        ensure!(
            (32..=384).contains(&self.audio_bitrate),
            "AACBitrateKbps must be 32..384"
        );
        ensure!(self.channels <= 8, "AACChannels must be 0..8");
        ensure!(
            self.sample_rate <= 192000,
            "AACSamplerate must be 0..192000"
        );
        ensure!(
            (100..=30000).contains(&self.video_bitrate),
            "VideoBitrate must be 100..30000"
        );
        ensure!(
            matches!(self.max_video_height, 720 | 1080 | 2160),
            "MaxVideoHeight must be 720, 1080 or 2160"
        );
        Ok(())
    }

    fn wire(&self, native: bool) -> Value {
        let mut settings = json!(self);
        if !native {
            settings["HDRToSDR"] = json!(false);
            settings["GPUToneMapping"] = json!(false);
            settings["TranscodeH264"] = json!(true);
            settings["TranscodeH265"] = json!(true);
            settings["HardwareAcceleration"] = json!(false);
            settings["HardwareDecoding"] = json!(false);
            settings["UseGPU"] = json!(false);
            settings["MpegTS"] = json!(false);
            settings["DownmixCompensation"] = json!(false);
            for codec in ["AV1", "VP9", "VP8", "AVI"] {
                settings[format!("Transcode{codec}")] = json!(true);
            }
        }
        settings
    }
}

pub(super) fn check_binaries() -> anyhow::Result<String> {
    let probe = Command::new("ffprobe")
        .arg("-version")
        .output()
        .context("--hls needs ffprobe")?;
    ensure!(probe.status.success(), "ffprobe is unavailable");
    let encoders = Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .output()
        .context("--hls needs FFmpeg")?;
    let list = String::from_utf8_lossy(&encoders.stdout);
    ensure!(
        encoders.status.success() && list.contains(" libx264 ") && list.contains(" aac "),
        "--hls needs FFmpeg with libx264 and AAC encoders"
    );
    let version = Command::new("ffmpeg").arg("-version").output()?;
    Ok(String::from_utf8_lossy(&version.stdout)
        .lines()
        .next()
        .unwrap_or("FFmpeg")
        .to_owned())
}

pub async fn echo(State(app): State<App>) -> Result<Json<Value>> {
    let hls = service(&app)?;
    if let Some(worker) = &hls.native {
        let caps = &worker.capabilities;
        let disabled = json!({"found": false, "available": false, "works": false});
        return Ok(Json(json!({
            "engine": "gstreamer",
            "gstreamer": {
                "found": true,
                "available": true,
                "works": true,
                "version": caps.version
            },
            "gst_discoverer": {
                "found": true,
                "available": true,
                "works": true,
                "version": caps.version,
                "engine": "native-demux"
            },
            "capabilities": caps,
            "hdr_tone_mapping": {
                "found": true,
                "available": true,
                "works": true,
                "engine": "rust",
                "gpu": caps.gpu_tone_mapping,
                "transfers": ["pq", "hlg"]
            },
            "embedded_runtime": disabled,
        })));
    }
    Ok(Json(json!({
        "engine": "ffmpeg",
        "ffmpeg": {"found": true, "available": true, "works": true, "version": hls.version},
        "gstreamer": {"found": false, "available": false, "works": false}
    })))
}

pub async fn get(State(app): State<App>, Extension(access): Extension<Access>) -> Json<Value> {
    let Some(hls) = &app.hls else {
        return Json(json!({"built_in": false}));
    };
    let native = hls.native.is_some();
    let mut result = json!({
        "built_in": true,
        "engine": if native { "gstreamer" } else { "ffmpeg" },
        "config": hls.config.read().wire(native),
        "defaults": Config::default().wire(native)
    });
    if access.admin
        && let Some(worker) = &hls.native
    {
        // The worker is linked with GStreamer at build time. Its executable
        // is selected at launch, never by an incoming settings request.
        result["runtime"] = json!({
            "version": worker.capabilities.version,
            "worker": worker.path(),
        });
    }
    Json(result)
}

#[derive(Deserialize)]
struct Change {
    #[serde(default)]
    action: String,
    config: Option<serde_json::Map<String, Value>>,
}

pub async fn update(
    State(app): State<App>,
    Extension(access): Extension<Access>,
    Extension(action): Extension<Action>,
    body: Bytes,
) -> Result<Json<Value>> {
    let hls = service(&app)?;
    app.writable()?;
    let request: Change = decode(&body)?;
    action.record(&request.action);
    if !access.admin && !app.library.args.player_access() {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            "local administration required".into(),
        ));
    }
    let _edit = hls.edits.lock().await;
    let next = match request.action.as_str() {
        "def" => Config::default(),
        "set" | "" => {
            // Different players and the panel can update different subsets of fields.
            // Merge under the edit lock so either client can send just its changes.
            let changes = request
                .config
                .ok_or_else(|| ApiError::bad("config is required"))?;
            let mut merged = json!(*hls.config.read());
            merged
                .as_object_mut()
                .expect("HLS config is an object")
                .extend(changes);
            serde_json::from_value(merged).map_err(ApiError::bad)?
        }
        _ => return Err(ApiError::bad("unknown action")),
    };
    next.validate().map_err(ApiError::bad)?;
    if let Some(worker) = &hls.native {
        if next.channels > 2 && !worker.capabilities.multichannel_aac {
            return Err(ApiError::bad("multichannel AAC requires avenc_aac"));
        }
        if next.max_video_height > worker.capabilities.max_video_height {
            return Err(ApiError::bad("update crabserver-gst for UHD encoding"));
        }
    }
    app.library.store.save("hls", &next).await?;
    *hls.config.write() = next;
    Ok(Json(json!({"status": "ok"})))
}
