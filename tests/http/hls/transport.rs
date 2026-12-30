use super::*;

pub(super) fn check_continuity(data: &[u8]) {
    let mut last = std::collections::BTreeMap::new();
    assert_eq!(data.len() % 188, 0);
    for (n, packet) in data.chunks_exact(188).enumerate() {
        assert_eq!(packet[0], 0x47);
        let pid = u16::from_be_bytes([packet[1] & 31, packet[2]]);
        if pid == 0x1fff {
            continue;
        }
        let cc = packet[3] & 15;
        if let Some(previous) = last.insert(pid, cc) {
            let advance = u8::from(packet[3] & 0x10 != 0);
            assert_eq!(cc, (previous + advance) & 15, "PID {pid}, packet {n}");
        }
    }
    assert_eq!(last.keys().copied().collect::<Vec<_>>(), [0, 32, 256, 257]);
}

async fn open(server: &Server, hash: &str, index: u64, sid: &str) -> Result<String> {
    let master = server
        .get_text(&format!("/gst/{hash}/master.m3u8?index={index}&sid={sid}"))
        .await?;
    let variant = master
        .lines()
        .find(|line| line.starts_with("/gst"))
        .unwrap();
    server.get_text(variant).await
}

async fn probe(path: &Path, data: &[u8]) -> Result<Value> {
    tokio::fs::write(path, data).await?;
    let result = Command::new("ffprobe")
        .args(["-v", "error", "-count_frames", "-show_entries"])
        .args(["stream=codec_name,start_pts,nb_read_frames", "-of", "json"])
        .arg(path)
        .output()
        .await?;
    assert!(
        result.status.success() && result.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let info: Value = serde_json::from_slice(&result.stdout)?;
    Ok(info["streams"].clone())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn edit_lists_preserve_cold_seek_frames_and_timestamps() -> Result<()> {
    let Ok(worker) = std::env::var("CRAB_TEST_GST_WORKER") else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let source = dir.path().join("source.mp4");
    let status = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x180:r=25",
        ])
        .args(["-f", "lavfi", "-i", "sine=frequency=880:sample_rate=48000"])
        .args(["-t", "13", "-c:v", "libx264", "-preset", "veryfast"])
        .args(["-g", "75", "-bf", "3", "-sc_threshold", "0"])
        .args(["-c:a", "aac", "-ac", "2"])
        .arg(&source)
        .status()
        .await?;
    assert!(status.success());
    let mut files = Vec::new();
    for (name, video, audio) in [("video.mp4", "1:v", "0:a"), ("audio.mp4", "0:v", "1:a")] {
        let path = dir.path().join(name);
        let status = Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&source)
            .args(["-itsoffset", "0.600", "-i"])
            .arg(&source)
            .args(["-map", video, "-map", audio, "-c", "copy"])
            .arg(&path)
            .status()
            .await?;
        assert!(status.success());
        files.push((name, tokio::fs::read(path).await?));
    }
    let seed = Seeder::from_files(files).await?;
    let server = Server::start(
        dir.path(),
        &[
            "--peer",
            &seed.addr.to_string(),
            "--gst",
            "--gst-worker",
            &worker,
        ],
    )
    .await?;
    let echo: Value = serde_json::from_slice(&server.get_bytes("/gst/echo").await?)?;
    let caps = &echo["capabilities"];
    if caps["ts_muxer"] != true || caps["x264"] != true {
        server.stop().await?;
        seed.session.stop().await;
        return Ok(());
    }
    let added = server.upload(seed.torrent.clone()).await?;
    let hash = added["hash"].as_str().unwrap();
    let output = dir.path().join("check.ts");
    for file in added["file_stats"].as_array().unwrap() {
        let index = file["id"].as_u64().unwrap();
        let video_delay = file["path"].as_str().unwrap().ends_with("video.mp4");
        for transcode in [false, true] {
            if !transcode && caps["h264_remux"] != true {
                continue;
            }
            server
                .query(
                    "/gst/settings",
                    json!({"config": {"TranscodeH264": transcode, "UseGPU": false}}),
                )
                .await?;
            let list = open(&server, hash, index, "warm").await?;
            let parts: Vec<_> = list
                .lines()
                .filter(|line| line.starts_with("/gst"))
                .collect();
            assert_eq!(parts.len(), 3, "{list}");
            if video_delay && !transcode {
                assert!(list.contains("#EXTINF:6.600000,"), "{list}");
            }
            let mut joined = Vec::new();
            let mut last = Value::Null;
            for (n, url) in parts.iter().enumerate() {
                let part = server.get_bytes(url).await?;
                last = probe(&output, &part).await?;
                if n == 0 {
                    let start = if video_delay {
                        324_144_000
                    } else {
                        324_090_000
                    };
                    assert_eq!(last[0]["start_pts"], start);
                }
                joined.extend_from_slice(&part);
            }
            check_continuity(&joined);
            let all = probe(&output, &joined).await?;
            assert_eq!(all[0]["nb_read_frames"], "325");
            let cold = open(&server, hash, index, "cold").await?;
            let url = cold.lines().rfind(|line| line.starts_with("/gst")).unwrap();
            let direct = probe(&output, &server.get_bytes(url).await?).await?;
            assert_eq!(direct, last, "cold seek, {list}");
            if video_delay && transcode {
                assert_eq!(direct[0]["nb_read_frames"], "40");
            }
            if !video_delay {
                assert_eq!(direct[1]["nb_read_frames"], "75");
            }
        }
    }
    server.stop().await?;
    seed.session.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn captions_follow_the_selected_container_and_cast_keeps_fmp4() -> Result<()> {
    let Ok(worker) = std::env::var("CRAB_TEST_GST_WORKER") else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let seed = sample(dir.path()).await?;
    let server = Server::start(
        dir.path(),
        &[
            "--peer",
            &seed.addr.to_string(),
            "--gst",
            "--gst-worker",
            &worker,
        ],
    )
    .await?;
    let added = server.upload(seed.torrent.clone()).await?;
    let hash = added["hash"].as_str().unwrap();
    let file = |suffix: &str| {
        added["file_stats"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["path"].as_str().unwrap().ends_with(suffix))
            .unwrap()["id"]
            .as_u64()
            .unwrap()
    };
    let index = file(".mkv");
    let ext = file(".srt");
    let echo: Value = serde_json::from_slice(&server.get_bytes("/gst/echo").await?)?;
    let transport = echo["capabilities"]["ts_muxer"] == true;
    let list = open(&server, hash, index, "player").await?;
    assert_eq!(list.contains("#EXT-X-MAP:"), !transport);
    let first = list.lines().find(|line| line.starts_with("/gst")).unwrap();
    let segment = server.get_bytes(first).await?;
    if transport {
        assert!(first.contains(".ts?"));
        let info = probe(&dir.path().join("captions.ts"), &segment).await?;
        assert_eq!(info[0]["start_pts"], 324_090_000);
    } else {
        assert!(first.contains(".m4s?"));
        assert_eq!(&segment[4..8], b"moof");
    }
    let range = server
        .client
        .get(server.url(first))
        .header("Range", "bytes=172-210")
        .send()
        .await?;
    assert_eq!(range.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(range.bytes().await?, &segment[172..211]);

    let direct = server
        .get_text(&format!("/subs/{hash}/{index}?track={ext}"))
        .await?;
    assert!(direct.contains("Hello") && !direct.contains("X-TIMESTAMP-MAP"));
    let grant: Value = server
        .client
        .post(server.url("/cast/open"))
        .json(&json!({"hash": hash, "index": index, "audio": 0, "hls": true}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let cast = server.get_text(grant["path"].as_str().unwrap()).await?;
    let variant = cast.lines().find(|line| line.starts_with("/gst")).unwrap();
    assert!(server.get_text(variant).await?.contains("#EXT-X-MAP:"));
    let cast_id = format!("cast-{}", grant["id"].as_str().unwrap());
    for (sid, mapped) in [("player", transport), (cast_id.as_str(), false)] {
        let prefix = format!("/gst/{hash}.{sid}/subs/");
        for (track, expected) in [
            ("0".to_string(), "Встроенные"),
            (format!("ext-{ext}"), "Hello"),
        ] {
            let playlist = server.get_text(&format!("{prefix}{track}.m3u8")).await?;
            let url = playlist
                .lines()
                .find(|line| line.ends_with(".vtt"))
                .unwrap();
            assert!(url.starts_with(&prefix));
            let vtt = server.get_text(url).await?;
            assert!(vtt.starts_with("WEBVTT") && vtt.contains(expected), "{vtt}");
            assert_eq!(
                vtt.contains("X-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:324090000"),
                mapped
            );
        }
        let invalid = format!("{prefix}ext-{index}.vtt");
        let response = server.client.get(server.url(&invalid)).send().await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    assert_eq!(open(&server, hash, index, "player").await?, list);
    server.stop().await?;
    seed.session.stop().await;
    Ok(())
}

async fn downmix_level(server: &Server, hash: &str, path: &Path) -> Result<f32> {
    let list = open(server, hash, 1, "downmix").await?;
    let first = list.lines().find(|line| line.starts_with("/gst")).unwrap();
    let mut media = Vec::new();
    if let Some((_, rest)) = list.split_once("#EXT-X-MAP:URI=\"") {
        let init = rest.split_once('"').unwrap().0;
        media.extend_from_slice(&server.get_bytes(init).await?);
    }
    media.extend_from_slice(&server.get_bytes(first).await?);
    tokio::fs::write(path, media).await?;
    let decoded = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args([
            "-map", "0:a:0", "-ac", "2", "-ar", "48000", "-f", "f32le", "pipe:1",
        ])
        .output()
        .await?;
    assert!(
        decoded.status.success(),
        "{}",
        String::from_utf8_lossy(&decoded.stderr)
    );
    let samples: Vec<_> = decoded
        .stdout
        .as_chunks::<4>()
        .0
        .iter()
        .copied()
        .map(f32::from_le_bytes)
        .collect();
    assert!(samples.len() >= 240_000);
    // Inspect the decoded AAC, including the loud second half. A ceiling
    // on PCM alone is not enough to prevent overshoot in the player.
    assert!(samples.iter().all(|sample| sample.abs() <= 1.0));
    let quiet = &samples[48_000..96_000];
    Ok((quiet.iter().map(|s| s * s).sum::<f32>() / quiet.len() as f32).sqrt())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downmix_setting_applies_on_reopening_the_same_playlist() -> Result<()> {
    let Ok(worker) = std::env::var("CRAB_TEST_GST_WORKER") else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let source = dir.path().join("surround.mkv");
    let tone = "(0.05+0.75*gte(t,1.5))*sin(2*PI*997*t)";
    let audio = format!("aevalsrc=exprs='{}':c=5.1:s=48000", [tone; 6].join("|"));
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=s=160x90:r=25"])
        .args(["-f", "lavfi", "-i", &audio, "-t", "3"])
        .args(["-c:v", "libx264", "-c:a", "flac"])
        .arg(&source)
        .status()
        .await?;
    assert!(status.success());
    let seed = Seeder::from_files(vec![("surround.mkv", tokio::fs::read(source).await?)]).await?;
    let server = Server::start(
        dir.path(),
        &[
            "--peer",
            &seed.addr.to_string(),
            "--gst",
            "--gst-worker",
            &worker,
        ],
    )
    .await?;
    let echo: Value = serde_json::from_slice(&server.get_bytes("/gst/echo").await?)?;
    if echo["capabilities"]["downmix_compensation"] == true {
        let added = server.upload(seed.torrent.clone()).await?;
        let hash = added["hash"].as_str().unwrap();
        let path = dir.path().join("segment");
        let restored = downmix_level(&server, hash, &path).await?;
        server
            .query(
                "/gst/settings",
                json!({"config": {"DownmixCompensation": false}}),
            )
            .await?;
        let original = downmix_level(&server, hash, &path).await?;
        let db = 20.0 * (restored / original).log10();
        assert!((9.5..11.0).contains(&db), "gain {db} dB");
    }
    server.stop().await?;
    seed.session.stop().await;
    Ok(())
}
