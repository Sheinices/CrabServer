//! Small, versioned protocol for the optional GStreamer process. A worker
//! has access to a single input. Each response is independently bounded.

use serde::{Deserialize, Serialize};

pub const VERSION: u32 = 2;
pub const MAX_CHUNK: usize = 64 * 1024;
pub const MAX_SEGMENT: u64 = 64 * 1024 * 1024;
/// Headroom for decode timestamps before the first presentation timestamp.
pub const TS_LEAD_SECONDS: u64 = 1;
pub const AAC_RATES: &[u32] = &[
    7350, 8000, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000, 64000, 88200, 96000,
];

#[derive(Debug, Deserialize, Serialize)]
pub struct Capabilities {
    pub protocol: u32,
    pub version: String,
    pub videotoolbox: bool,
    pub videotoolbox_decode: bool,
    #[serde(default)]
    pub hardware_encoders: Vec<VideoMode>,
    #[serde(default)]
    pub gpu_tone_mapping: Option<String>,
    pub x264: bool,
    pub h264_remux: bool,
    pub h265_remux: bool,
    #[serde(default)]
    pub av1_remux: bool,
    #[serde(default)]
    pub vp9_remux: bool,
    #[serde(default)]
    pub multichannel_aac: bool,
    #[serde(default)]
    pub downmix_compensation: bool,
    #[serde(default = "legacy_height")]
    pub max_video_height: u32,
    #[serde(default)]
    pub continuous: bool,
    #[serde(default)]
    pub continuous_remux: bool,
    /// The worker can write MPEG-TS segments for H.264.
    #[serde(default)]
    pub ts_muxer: bool,
}

fn legacy_height() -> u32 {
    1080
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Container {
    Matroska,
    Mp4,
    Avi,
}

#[derive(Serialize, Deserialize)]
pub struct Request {
    pub protocol: u32,
    pub url: String,
    pub container: Container,
    pub job: Job,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "op")]
pub enum Job {
    Probe,
    Segment(Segment),
    /// The first segment is followed by optional big-endian u64 end times.
    /// Each reply consists of u32-length-prefixed chunks and a zero terminator.
    Transcode(Segment),
    /// Same framing as Transcode, with boundaries taken from the file index.
    Remux(Segment),
    Subtitles {
        index: usize,
        ass: bool,
        start_ns: u64,
        stop_ns: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoMode {
    CopyH264,
    CopyH265,
    CopyAv1,
    CopyVp9,
    VideoToolbox,
    Nvenc,
    Qsv,
    Amf,
    Vaapi,
    MediaFoundation,
    D3d12,
    X264,
}

impl VideoMode {
    pub fn is_copy(self) -> bool {
        matches!(
            self,
            Self::CopyH264 | Self::CopyH265 | Self::CopyAv1 | Self::CopyVp9
        )
    }
}

#[derive(Deserialize, Serialize)]
pub struct Segment {
    pub start_ns: u64,
    pub stop_ns: u64,
    pub video_index: usize,
    #[serde(default)]
    pub source_pixels: u64,
    pub video_codec: String,
    pub video_mode: VideoMode,
    #[serde(default)]
    pub hardware_decoding: bool,
    #[serde(default)]
    pub gpu_tone_mapping: bool,
    pub tone_map: Option<Transfer>,
    pub video_bitrate: u32,
    pub ultrafast: bool,
    pub width: u32,
    pub height: u32,
    pub audio: Option<Audio>,
    /// MPEG-TS instead of fragmented MP4. Valid for H.264 output only.
    #[serde(default)]
    pub transport_stream: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Transfer {
    Pq,
    Hlg,
}

#[derive(Deserialize, Serialize)]
pub struct Audio {
    pub index: usize,
    pub copy: bool,
    pub channels: u32,
    #[serde(default)]
    pub downmix_compensation: bool,
    pub rate: u32,
    pub bitrate: u32,
}
