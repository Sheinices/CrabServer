use std::{process::Stdio, time::Duration};

use anyhow::{Context, ensure};
use axum::body::Bytes;
use tempfile::NamedTempFile;
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

use super::{ApiError, App, Result, Session, fragment::Part, probe, service};
use crate::config::MIB;

fn input(url: &str, start: u32) -> Command {
    let mut cmd = Command::new("ffmpeg");
    cmd.kill_on_drop(true)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .args(["-hide_banner", "-nostdin", "-v", "error"])
        .args([
            "-max_alloc",
            "67108864",
            "-threads",
            "2",
            "-filter_threads",
            "1",
        ])
        .args([
            "-protocol_whitelist",
            "http,tcp",
            "-format_whitelist",
            probe::INPUT_FORMATS,
        ])
        .args(["-probesize", "8388608", "-analyzeduration", "8000000"]);
    if start > 0 {
        cmd.arg("-ss").arg(start.to_string());
    }
    cmd.arg("-i").arg(url);
    cmd
}

fn video_command(url: &str, session: &Session, number: u32) -> Command {
    let options = &session.config;
    let start = number * options.segment_seconds;
    let mut cmd = input(url, start);
    let preset = if options.x264_ultrafast {
        "ultrafast"
    } else {
        "veryfast"
    };
    let height = options.max_video_height;
    let width = height * 16 / 9;
    let filter = format!(
        "scale=w='min(iw,{width})':h='min(ih,{height})':force_original_aspect_ratio=decrease:force_divisible_by=2"
    );
    cmd.arg("-t")
        .arg(format!("{:.6}", session.seconds(number)))
        .args(["-map_metadata", "-1", "-map_chapters", "-1", "-sn", "-dn"])
        .arg("-map")
        .arg(format!("0:v:{}", session.info.video().index))
        .args(["-vf", &filter, "-c:v", "libx264", "-pix_fmt", "yuv420p"])
        .args(["-preset", preset, "-tune", "zerolatency", "-threads:v", "2"])
        .args([
            "-crf",
            "21",
            "-bf",
            "0",
            "-g",
            "10000",
            "-sc_threshold",
            "0",
        ])
        .arg("-maxrate")
        .arg(format!("{}k", options.video_bitrate))
        .arg("-bufsize")
        .arg(format!("{}k", options.video_bitrate * 2));
    if session.info.audio_count() > 0 {
        cmd.arg("-map").arg(format!("0:a:{}", session.audio)).args([
            "-c:a",
            "aac",
            "-threads:a",
            "1",
        ]);
        if options.channels != 0 {
            cmd.arg("-ac").arg(options.channels.to_string());
        }
        cmd.arg("-ar")
            .arg(session.sample_rate().to_string())
            .arg("-b:a")
            .arg(format!("{}k", options.audio_bitrate));
    }
    // One closed GOP per invocation. A fixed timescale lets us rebase tfdt
    // to the requested point in the VOD timeline without encoding its prefix.
    cmd.args([
        "-avoid_negative_ts",
        "disabled",
        "-video_track_timescale",
        "90000",
    ])
    .args([
        "-movflags",
        "+empty_moov+default_base_moof+frag_keyframe+skip_trailer",
    ])
    .args(["-fs", "67108864", "-f", "mp4", "pipe:1"]);
    cmd
}

pub(super) async fn part(app: &App, session: &Session, number: u32) -> Result<Part> {
    let ops = async {
        let hls = service(app)?;
        if let Some(worker) = &hls.native {
            return worker.part(app, &hls.workers, session, number).await;
        }
        let _slot = hls.workers.acquire().await.map_err(ApiError::busy)?;
        let bridge = probe::Input::open(
            app,
            session.active.clone(),
            &session.file,
            Some(session.access),
        )
        .await?;
        let temp = NamedTempFile::new().map_err(ApiError::busy)?;
        let status = video_command(&bridge.url, session, number)
            .stdout(Stdio::from(temp.reopen().map_err(ApiError::busy)?))
            .status()
            .await
            .map_err(ApiError::busy)?;
        if !status.success() {
            return Err(ApiError::busy("FFmpeg could not transcode this segment"));
        }
        let start = number * session.config.segment_seconds;
        let rate = session.sample_rate();
        tokio::task::spawn_blocking(move || Part::prepare(temp, number, start, rate))
            .await
            .map_err(ApiError::busy)?
            .map_err(ApiError::busy)
    };
    tokio::select! {
        _ = session.cancel.cancelled() => Err(ApiError::missing()),
        result = timeout(Duration::from_secs(90), ops) => result.map_err(ApiError::timeout)?,
    }
}

pub(super) async fn captions(
    app: &App,
    session: &Session,
    index: usize,
    start: u32,
    seconds: u32,
) -> Result<Bytes> {
    let ops = async {
        let _slot = service(app)?
            .workers
            .acquire()
            .await
            .map_err(ApiError::busy)?;
        let bridge = probe::Input::open(app, session.active.clone(), &session.file, None).await?;
        if let Some(worker) = &service(app)?.native {
            return worker
                .captions(&bridge.url, session, index, start, seconds)
                .await
                .map_err(ApiError::busy);
        }
        let mut child = input(&bridge.url, start)
            .arg("-t")
            .arg(seconds.to_string())
            .arg("-map")
            .arg(format!("0:s:{index}"))
            .arg("-output_ts_offset")
            .arg(start.to_string())
            .args(["-c:s", "webvtt", "-f", "webvtt", "pipe:1"])
            .stdout(Stdio::piped())
            .spawn()
            .map_err(ApiError::busy)?;
        let mut bytes = Vec::new();
        child
            .stdout
            .take()
            .context("missing subtitle stream")?
            .take(MIB + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(ApiError::busy)?;
        if bytes.len() as u64 > MIB {
            return Err(ApiError::busy("embedded captions too large"));
        }
        let status = child.wait().await.map_err(ApiError::busy)?;
        validate_vtt(&bytes, status.success()).map_err(ApiError::bad)?;
        Ok(Bytes::from(bytes))
    };
    tokio::select! {
        _ = session.cancel.cancelled() => Err(ApiError::missing()),
        result = timeout(Duration::from_secs(60), ops) => result.map_err(ApiError::timeout)?,
    }
}

fn validate_vtt(data: &[u8], success: bool) -> anyhow::Result<()> {
    ensure!(
        success && data.starts_with(b"WEBVTT"),
        "unavailable subtitle track"
    );
    Ok(())
}
