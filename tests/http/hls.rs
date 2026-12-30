use std::path::Path;
use tokio::process::Command;

use super::*;

#[path = "hls/hdr.rs"]
mod hdr;

#[path = "hls/settings.rs"]
mod settings;

#[path = "hls/transport.rs"]
mod transport;

#[cfg(unix)]
#[path = "hls/reuse.rs"]
mod reuse;

async fn sample(dir: &Path) -> Result<Seeder> {
    let path = dir.join("video.mkv");
    let captions = dir.join("source.srt");
    tokio::fs::write(&captions, "1\n00:00:00,500 --> 00:00:01,900\nВстроенные\n").await?;
    let status = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x180:r=25",
        ])
        .args(["-f", "lavfi", "-i", "sine=frequency=440"])
        .args(["-f", "lavfi", "-i", "sine=frequency=880"])
        .arg("-i")
        .arg(&captions)
        .args(["-map", "0:v", "-map", "1:a", "-map", "2:a", "-map", "3:s"])
        .args([
            "-metadata:s:a:0",
            "language=eng",
            "-metadata:s:a:1",
            "language=rus",
        ])
        .args(["-metadata:s:a:1", "title=Русская дорожка"])
        .args(["-t", "5.5", "-c:v", "mpeg4", "-c:a", "flac", "-c:s", "srt"])
        .arg(&path)
        .status()
        .await?;
    assert!(status.success());
    Seeder::from_files(vec![
        ("Demo.mkv", tokio::fs::read(path).await?),
        (
            "Demo.eng.srt",
            b"1\n00:00:00,100 --> 00:00:03,000\nHello\n".to_vec(),
        ),
    ])
    .await
}

impl Server {
    async fn get_bytes(&self, path: &str) -> Result<bytes::Bytes> {
        let response = self.client.get(self.url(path)).send().await?;
        assert!(
            response.status().is_success(),
            "GET {path} failed with {} {}",
            response.status(),
            response.text().await?
        );
        Ok(response.bytes().await?)
    }

    async fn get_text(&self, path: &str) -> Result<String> {
        Ok(String::from_utf8(self.get_bytes(path).await?.to_vec())?)
    }
}

async fn frequency(file: &Path, time: &str) -> Result<f64> {
    let result = Command::new("ffmpeg")
        .args(["-v", "error", "-ss", time, "-i"])
        .arg(file)
        .args([
            "-t", "1", "-vn", "-ac", "1", "-ar", "8000", "-f", "s16le", "pipe:1",
        ])
        .output()
        .await?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let samples: Vec<_> = result
        .stdout
        .chunks_exact(2)
        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    assert!(samples.len() > 7900);
    let crossings = samples
        .windows(2)
        .filter(|pair| pair[0] < 0 && pair[1] >= 0)
        .count();
    Ok(crossings as f64 * 8000.0 / samples.len() as f64)
}

/// H.264 leaves as MPEG-TS wherever the worker has the muxer, so a test
/// about one container says which one it means.
async fn choose_container(server: &Server, transport_stream: bool) -> Result<()> {
    let updated = server
        .query(
            "/gst/settings",
            json!({"config": {"MpegTS": transport_stream}}),
        )
        .await?;
    assert_eq!(updated["status"], "ok");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hls_seek_two_audio_tracks_and_captions() -> Result<()> {
    verify_hls(None).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_hls_seek_two_audio_tracks_and_captions() -> Result<()> {
    let Ok(worker) = std::env::var("CRAB_TEST_GST_WORKER") else {
        eprintln!("optional CRAB_TEST_GST_WORKER not set");
        return Ok(());
    };
    verify_hls(Some(&worker)).await
}

async fn verify_hls(worker: Option<&str>) -> Result<()> {
    let Ok(encoders) = Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .output()
        .await
    else {
        return Ok(());
    };
    if !String::from_utf8_lossy(&encoders.stdout).contains(" libx264 ")
        || Command::new("ffprobe")
            .arg("-version")
            .output()
            .await
            .is_err()
    {
        eprintln!("optional FFmpeg / libx264 installation unavailable");
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let seed = sample(dir.path()).await?;
    let addr = seed.addr.to_string();
    let mut args = vec!["--peer", &addr, "--prisma"];
    if let Some(worker) = worker {
        args.extend(["--gst", "--gst-worker", worker]);
    } else {
        args.push("--hls");
    }
    let server = Server::start(dir.path(), &args).await?;
    let added = server.upload(seed.torrent.clone()).await?;
    let hash = added["hash"].as_str().unwrap();
    let index = added["file_stats"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"].as_str().unwrap().ends_with(".mkv"))
        .unwrap()["id"]
        .as_u64()
        .unwrap();
    let status: Value = serde_json::from_slice(&server.get_bytes("/gst/echo").await?)?;
    assert_eq!(
        status["engine"],
        if worker.is_some() {
            "gstreamer"
        } else {
            "ffmpeg"
        }
    );
    if worker.is_some() {
        choose_container(&server, false).await?;
    }
    let updated = server
        .query(
            "/gst/settings",
            json!({
                "action": "set",
                "config": {"MaxTasks": 0, "VideoBitrate": 30000, "AACSamplerate": 0}
            }),
        )
        .await?;
    assert_eq!(updated["status"], "ok");
    let stored: Value = serde_json::from_slice(&server.get_bytes("/gst/settings").await?)?;
    assert_eq!(stored["config"]["VideoBitrate"], 30000);
    assert_eq!(stored["config"]["DownmixCompensation"], worker.is_some());
    let cfg = server
        .query(
            "/gst/settings",
            json!({
                "action": "set",
                "config": {"SegmentSeconds": 2, "MaxTasks": 2, "AACChannels": 0}
            }),
        )
        .await?;
    assert_eq!(cfg["status"], "ok");
    let probe: Value = serde_json::from_slice(
        &server
            .get_bytes(&format!("/gst/{hash}/probe?index={index}"))
            .await?,
    )?;
    assert_eq!(probe["Tracks"][1]["Type"], "audio", "{probe}");
    assert_eq!(probe["Tracks"][1]["Index"], 0);
    assert_eq!(probe["Tracks"][2]["Index"], 1);
    assert_eq!(probe["Tracks"][2]["Language"], "rus");
    assert_eq!(probe["Tracks"][2]["Title"], "Русская дорожка");
    assert!(server.app.library.store.viewed(Some(hash))?.is_empty());

    for audio in [0, 1] {
        let id = format!("{hash}.tv{audio}");
        let url = format!("/gst/{hash}/master.m3u8?sid=tv{audio}&index={index}&audio={audio}");
        let master = server.get_text(&url).await?;
        let variant = format!("/gst/{id}/video.m3u8?audio={audio}");
        assert!(master.contains(&variant), "{master}");
        assert!(master.contains("/subs/0.m3u8"), "{master}");
        assert!(master.contains("/subs/ext-"), "{master}");
        let video = server.get_text(&variant).await?;
        assert_eq!(video.matches("#EXTINF:").count(), 3, "{video}");
        let parts: Vec<_> = video
            .lines()
            .filter(|line| line.starts_with("/gst"))
            .collect();
        let init = format!("/gst/{id}/init.mp4?audio={audio}");
        let mut bytes = server.get_bytes(&init).await?.to_vec();
        let mid = server.get_bytes(parts[1]).await?;
        let slice = server
            .client
            .get(server.url(parts[1]))
            .header("Range", "bytes=0-63")
            .send()
            .await?;
        assert_eq!(slice.status(), StatusCode::PARTIAL_CONTENT);
        assert!(slice.bytes().await? == mid[..64]);
        bytes.extend_from_slice(&server.get_bytes(parts[0]).await?);
        bytes.extend_from_slice(&mid);
        bytes.extend_from_slice(&server.get_bytes(parts[2]).await?);
        let path = dir.path().join(format!("output-{audio}.mp4"));
        tokio::fs::write(&path, bytes).await?;
        let probe = Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "a:0"])
            .args(["-show_entries", "stream=channels", "-of", "json"])
            .arg(&path)
            .output()
            .await?;
        assert!(probe.status.success());
        let tracks: Value = serde_json::from_slice(&probe.stdout)?;
        assert_eq!(tracks["streams"][0]["channels"], 1);
        for time in ["0.25", "2.25", "4.25"] {
            let hz = frequency(&path, time).await?;
            let expected = 440.0 * (audio + 1) as f64;
            assert!(
                (hz - expected).abs() < 5.0,
                "expected {expected} Hz, got {hz} Hz"
            );
        }
        let subtitles = server.get_text(&format!("/gst/{id}/subs/0.m3u8")).await?;
        let vtt = subtitles
            .lines()
            .find(|line| line.ends_with(".vtt"))
            .unwrap();
        assert!(server.get_text(vtt).await?.contains("Встроенные"));
        let heartbeat: Value =
            serde_json::from_slice(&server.get_bytes(&format!("/gst/{id}/heartbeat")).await?)?;
        assert_eq!(heartbeat["Hash"], hash);
        let keepalive = server
            .client
            .head(server.url(&format!("/gst/{id}/heartbeat")))
            .send()
            .await?;
        assert_eq!(keepalive.status(), StatusCode::NO_CONTENT);
    }
    // Both session slots are used. A third viewer replaces only the least
    // recently used idle session and picks up the new subtitle preference.
    server
        .query(
            "/gst/settings",
            json!({"config": {"Subtitles": false, "Source": "play"}}),
        )
        .await?;
    let third = format!("/gst/{hash}/master.m3u8?sid=tv2&index={index}");
    let master = server.get_text(&third).await?;
    assert!(!master.contains("/subs/"));
    let expired = server
        .client
        .get(server.url(&format!("/gst/{hash}.tv0/heartbeat")))
        .send()
        .await?;
    assert_eq!(expired.status(), StatusCode::NOT_FOUND);
    server
        .get_bytes(&format!("/gst/remove?id={hash}.tv2"))
        .await?;
    server
        .get_bytes(&format!("/gst/{hash}.tv1/heartbeat"))
        .await?;
    // The last HTTP reader from a cancelled codec can still be unwinding.
    let last = server.app.library.active(hash).unwrap();
    let pending = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        drop(last);
    });
    server
        .get_bytes(&format!("/gst/remove?id={hash}.tv1"))
        .await?;
    pending.await?;
    assert!(server.app.library.active(hash).is_none());
    assert_eq!(server.app.library.engine.reserved_bytes(), 0);
    server.stop().await?;
    seed.session.stop().await;
    Ok(())
}

async fn frame_hashes(file: &Path) -> Result<Vec<String>> {
    let output = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-xerror", "-i"])
        .arg(file)
        .args([
            "-map",
            "0:v:0",
            "-fps_mode",
            "passthrough",
            "-f",
            "framemd5",
            "-",
        ])
        .output()
        .await?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.rsplit_once(','))
        .map(|(_, hash)| hash.trim().to_owned())
        .collect())
}

async fn packet_hashes(path: &Path) -> Result<Vec<String>> {
    let packets = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_packets",
            "-show_data_hash",
            "sha256",
            "-show_entries",
            "packet=data_hash",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .await?;
    assert!(packets.status.success());
    let data: Value = serde_json::from_slice(&packets.stdout)?;
    let packets = data["packets"].as_array().unwrap();
    assert!(!packets.is_empty());
    Ok(packets
        .iter()
        .map(|p| p["data_hash"].as_str().unwrap().to_owned())
        .collect())
}

/// Decode times of both tracks must increase even at HLS boundaries.
async fn verify_timing(path: &Path) -> Result<()> {
    let packets = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "packet=stream_index,pts_time,dts_time",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .await?;
    assert!(packets.status.success());
    let data: Value = serde_json::from_slice(&packets.stdout)?;
    let mut last = [None; 2];
    let mut video = Vec::new();
    for packet in data["packets"].as_array().unwrap() {
        let track = packet["stream_index"].as_u64().unwrap() as usize;
        let time = match packet["dts_time"].as_str() {
            Some(time) if time != "N/A" => time.parse::<f64>()?,
            _ => packet["pts_time"].as_str().unwrap().parse::<f64>()?,
        };
        if let Some(previous) = last[track] {
            assert!(
                time > previous,
                "track {track} decode times {previous} and {time}"
            );
        }
        last[track] = Some(time);
        if track == 0 {
            video.push(packet["pts_time"].as_str().unwrap().parse::<f64>()?);
        }
    }
    video.sort_by(f64::total_cmp);
    for (number, pts) in video.iter().enumerate() {
        let expected = video[0] + number as f64 / 25.0;
        assert!(
            (pts - expected).abs() <= 0.001,
            "frame {number}: expected {expected}, got {pts}"
        );
    }
    Ok(())
}

async fn verify_remux(worker: &str, name: &str, hevc: bool, transport_stream: bool) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let input = dir.path().join(name);
    let codec = if hevc {
        vec![
            "-c:v",
            "libx265",
            "-x265-params",
            "log-level=error:pools=2:scenecut=0",
        ]
    } else {
        vec!["-c:v", "libx264"]
    };
    let status = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error"])
        .args(["-f", "lavfi", "-i", "testsrc2=s=320x180:r=25"])
        .args(["-f", "lavfi", "-i", "sine=frequency=880:sample_rate=48000"])
        .args(codec)
        .args(["-t", "13", "-preset", "veryfast"])
        .args(["-g", "75", "-bf", "3", "-sc_threshold", "0"])
        .args(["-c:a", "aac", "-ac", "2"])
        .arg(&input)
        .status()
        .await?;
    assert!(status.success());
    let seed = Seeder::from_files(vec![(name, tokio::fs::read(&input).await?)]).await?;
    let server = Server::start(
        dir.path(),
        &[
            "--peer",
            &seed.addr.to_string(),
            "--gst",
            "--gst-worker",
            worker,
        ],
    )
    .await?;
    let echo: Value = serde_json::from_slice(&server.get_bytes("/gst/echo").await?)?;
    if transport_stream && echo["capabilities"]["ts_muxer"] != true {
        // An older worker, or GStreamer without mpegtsmux.
        server.stop().await?;
        seed.session.stop().await;
        return Ok(());
    }
    choose_container(&server, transport_stream).await?;
    let added = server.upload(seed.torrent.clone()).await?;
    let hash = added["hash"].as_str().unwrap();
    let url = format!("/gst/{hash}/master.m3u8?sid=test&index=1");
    let master = server
        .client
        .get(server.url(&url))
        .send()
        .await?
        .error_for_status()?;
    let expected_mode = if hevc { "copy-h265" } else { "copy-h264" };
    assert_eq!(master.headers()["x-crabserver-video"], expected_mode);
    let master = master.text().await?;
    assert!(master.contains(",RESOLUTION=320x180"));
    let url = master
        .lines()
        .find(|line| line.starts_with("/gst"))
        .unwrap();
    let video = server.get_text(url).await?;
    let parts: Vec<_> = video
        .lines()
        .filter(|line| line.starts_with("/gst"))
        .collect();
    assert_eq!(parts.len(), 3, "{video}");
    let seek = server.get_text(&format!("{url}&seconds=8")).await?;
    assert!(seek.contains("#EXT-X-MEDIA-SEQUENCE:1\n"));
    let init = format!("/gst/{hash}.test/init.mp4?audio=0");
    let mut bytes = Vec::new();
    if transport_stream {
        // No initialization segment: every piece stands on its own.
        assert!(video.starts_with("#EXTM3U\n#EXT-X-VERSION:6\n"), "{video}");
        assert!(!video.contains("#EXT-X-MAP"), "{video}");
        assert!(!seek.contains("#EXT-X-MAP"), "{seek}");
        let missing = server.client.get(server.url(&init)).send().await?;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    } else {
        bytes.extend_from_slice(&server.get_bytes(&init).await?);
    }
    let last = server.get_bytes(parts[2]).await?;
    bytes.extend_from_slice(&server.get_bytes(parts[0]).await?);
    bytes.extend_from_slice(&server.get_bytes(parts[1]).await?);
    bytes.extend_from_slice(&last);
    let expected = frame_hashes(&input).await?;
    if transport_stream {
        // Whole packets from the first byte, each piece a stretch of the film.
        transport::check_continuity(&bytes);
        let single = dir.path().join("single.ts");
        for part in &parts {
            assert!(part.ends_with(".ts?audio=0"), "{part}");
            let piece = server.client.get(server.url(part)).send().await?;
            assert_eq!(piece.headers()["content-type"], "video/mp2t");
            let piece = piece.bytes().await?;
            assert_eq!(piece.len() % 188, 0);
            assert_eq!(piece[0], 0x47);
            tokio::fs::write(&single, &piece).await?;
            let frames = frame_hashes(&single).await?;
            assert!(!frames.is_empty());
            assert!(
                expected
                    .windows(frames.len())
                    .any(|window| window == frames),
                "{part} does not decode into frames of the film"
            );
        }
    }
    let output = dir.path().join(if transport_stream {
        "joined.ts"
    } else {
        "joined.mp4"
    });
    tokio::fs::write(&output, &bytes).await?;
    let actual = frame_hashes(&output).await?;
    let diff = actual.iter().zip(&expected).position(|(a, b)| a != b);
    assert_eq!(
        actual.len(),
        expected.len(),
        "{name} first changed frame {diff:?}, {video}"
    );
    assert_eq!(diff, None, "{name}");
    if hevc {
        // A second parser after the Matroska demuxer can insert parameter
        // sets during a seek. Check SEI and other data too, not just pixels.
        let source = packet_hashes(&input).await?;
        let copied = packet_hashes(&output).await?;
        assert_eq!(copied.len(), source.len());
        for (index, (a, b)) in source.iter().zip(&copied).enumerate() {
            assert_eq!(a, b, "changed HEVC packet {index}");
        }
    }
    verify_timing(&output).await?;
    for time in ["0.25", "5.5", "11.5"] {
        let hz = frequency(&output, time).await?;
        assert!((hz - 880.0).abs() < 5.0, "expected 880 Hz, got {hz} Hz");
    }
    let switch = if hevc {
        "TranscodeH265"
    } else {
        "TranscodeH264"
    };
    server
        .query("/gst/settings", json!({"config": {(switch): true}}))
        .await?;
    let reopened = server
        .client
        .get(server.url(&format!("/gst/{hash}/master.m3u8?sid=test&index=1")))
        .send()
        .await?
        .error_for_status()?;
    assert!(matches!(
        reopened.headers()["x-crabserver-video"].to_str()?,
        "x264" | "videotoolbox" | "nvenc" | "qsv" | "amf" | "vaapi" | "media-foundation" | "d3d12"
    ));
    if transport_stream {
        // The encoder writes transport streams too.
        let video = server.get_text(url).await?;
        let first = video.lines().find(|line| line.starts_with("/gst")).unwrap();
        let piece = server.get_bytes(first).await?;
        assert_eq!(piece.len() % 188, 0);
        let path = dir.path().join("encoded.ts");
        tokio::fs::write(&path, &piece).await?;
        let streams = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_name",
                "-of",
                "csv=p=0",
            ])
            .arg(&path)
            .output()
            .await?;
        assert!(streams.status.success());
        let names = String::from_utf8_lossy(&streams.stdout);
        assert!(names.contains("h264") && names.contains("aac"), "{names}");
    }
    server.stop().await?;
    seed.session.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_hls_matroska_preserves_b_frames() -> Result<()> {
    if let Ok(worker) = std::env::var("CRAB_TEST_GST_WORKER") {
        verify_remux(&worker, "video.mkv", false, false).await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_hls_mp4_preserves_b_frames() -> Result<()> {
    if let Ok(worker) = std::env::var("CRAB_TEST_GST_WORKER") {
        verify_remux(&worker, "video.mp4", false, false).await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_hls_hevc_passthrough() -> Result<()> {
    if let Ok(worker) = std::env::var("CRAB_TEST_GST_WORKER") {
        let encoders = Command::new("ffmpeg")
            .args(["-hide_banner", "-encoders"])
            .output()
            .await?;
        if String::from_utf8_lossy(&encoders.stdout).contains(" libx265 ") {
            verify_remux(&worker, "video.mkv", true, false).await?;
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_hls_transport_stream_preserves_b_frames() -> Result<()> {
    if let Ok(worker) = std::env::var("CRAB_TEST_GST_WORKER") {
        verify_remux(&worker, "video.mkv", false, true).await?;
    }
    Ok(())
}
