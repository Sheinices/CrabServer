use super::*;

// Eight equal-width neutral patches. Both signals encode 203 cd/m² in
// the fifth patch. Merely rewriting the color tags would fail this check.
async fn ramp(dir: &Path, pq: bool) -> Result<Vec<u8>> {
    let path = dir.join(if pq { "pq.mkv" } else { "hlg.mkv" });
    let raw = dir.join("input.yuv");
    let levels: [f64; 8] = if pq {
        [0.0, 0.15, 0.3, 0.508, 0.581, 0.67, 0.752, 1.0]
    } else {
        [0.0, 0.15, 0.3, 0.5, 0.75, 0.86, 0.956, 1.0]
    };
    let mut row = Vec::new();
    for level in levels {
        let y = (64.0 + 876.0 * level).round() as u16;
        row.extend_from_slice(&y.to_le_bytes().repeat(40));
    }
    let mut frame = row.repeat(128);
    frame.extend_from_slice(&512u16.to_le_bytes().repeat(160 * 128));
    tokio::fs::write(&raw, frame).await?;

    let mut command = Command::new("ffmpeg");
    command
        .args(["-v", "error", "-stream_loop", "-1", "-f", "rawvideo"])
        .args(["-pixel_format", "yuv420p10le", "-video_size", "320x128"])
        .args(["-framerate", "24", "-i"])
        .arg(&raw)
        .args(["-t", "4", "-c:v", "libx265", "-preset", "ultrafast"]);
    if pq {
        command.args([
            "-vf",
            "setparams=range=limited:color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc",
        ]);
    } else {
        // Leave the container untagged. The HEVC stream describes HLG.
        command.args(["-colorspace", "bt2020nc"]);
    }
    let transfer = if pq { 16 } else { 18 };
    let status = command
        .arg("-x265-params")
        .arg(format!(
            "colorprim=9:transfer={transfer}:colormatrix=9:pools=2:frame-threads=2:log-level=error:keyint=48"
        ))
        .arg(&path)
        .status()
        .await?;
    assert!(status.success());
    Ok(tokio::fs::read(path).await?)
}

async fn check_output(path: &Path, expected: &[u8; 8]) -> Result<()> {
    let info = Command::new("ffprobe")
        .args(["-v", "error", "-count_frames", "-of", "json"])
        .args([
            "-show_entries",
            "stream=codec_name,color_primaries,color_transfer,color_space,nb_read_frames",
        ])
        .arg(path)
        .output()
        .await?;
    assert!(info.status.success());
    let json: Value = serde_json::from_slice(&info.stdout)?;
    let video = &json["streams"][0];
    assert_eq!(video["codec_name"], "h264");
    assert_eq!(video["nb_read_frames"], "48");
    for tag in ["color_space", "color_transfer", "color_primaries"] {
        assert_eq!(video[tag], "bt709");
    }

    let image = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args([
            "-frames:v",
            "1",
            "-pix_fmt",
            "yuv420p",
            "-f",
            "rawvideo",
            "-",
        ])
        .output()
        .await?;
    assert!(image.status.success());
    assert_eq!(image.stdout.len(), 320 * 128 * 3 / 2);
    for (column, reference) in expected.iter().enumerate() {
        let luma = image.stdout[320 * 64 + column * 40 + 20];
        assert!(luma.abs_diff(*reference) <= 5, "patch {column}: {luma}");
    }
    assert!(
        image.stdout[320 * 128..]
            .iter()
            .all(|c| c.abs_diff(128) <= 4)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pq_and_hlg_seek_to_correctly_mapped_sdr_frames() -> Result<()> {
    let Ok(worker) = std::env::var("CRAB_TEST_GST_WORKER") else {
        return Ok(());
    };
    let codecs = Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .output()
        .await?;
    if !String::from_utf8_lossy(&codecs.stdout).contains(" libx265 ") {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let seed = Seeder::from_files(vec![
        ("A.mkv", ramp(dir.path(), true).await?),
        ("B.mkv", ramp(dir.path(), false).await?),
    ])
    .await?;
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
    let torrent = server.upload(seed.torrent.clone()).await?;
    let hash = torrent["hash"].as_str().unwrap();
    let echo: Value = serde_json::from_slice(&server.get_bytes("/gst/echo").await?)?;
    assert_eq!(echo["hdr_tone_mapping"]["works"], true);
    for (index, signal, levels) in [
        (1, "pq", [16, 37, 68, 134, 167, 206, 235, 235]),
        (2, "hlg", [16, 48, 76, 109, 167, 199, 225, 235]),
    ] {
        server
            .query(
                "/gst/settings",
                json!({
                    "action": "set",
                    "config": {
                        "HDRToSDR": true,
                        "GPUToneMapping": index == 2,
                        "TranscodeH265": false,
                        "SegmentSeconds": 2,
                        "HardwareDecoding": index == 2,
                        "HardwareAcceleration": index == 2
                    }
                }),
            )
            .await?;
        let root = format!("/gst/{hash}");
        let url = format!("{root}/probe?index={index}");
        let probe: Value = serde_json::from_slice(&server.get_bytes(&url).await?)?;
        let track = &probe["Tracks"][0];
        assert_eq!(track["VideoTransfer"], signal);
        assert_eq!(track["BitDepth"], 10);

        let url = format!("{root}/master.m3u8?index={index}");
        let master = server
            .client
            .get(server.url(&url))
            .send()
            .await?
            .error_for_status()?;
        assert_eq!(
            master.headers()["x-crabserver-tone-map"],
            format!("{signal}-to-bt709")
        );
        assert_ne!(master.headers()["x-crabserver-video"], "copy-h265");
        let mut bytes = server
            .get_bytes(&format!("{root}/init.mp4"))
            .await?
            .to_vec();
        bytes.extend_from_slice(&server.get_bytes(&format!("{root}/seg/1.m4s")).await?);
        let path = dir.path().join(format!("{signal}.mp4"));
        tokio::fs::write(&path, bytes).await?;
        check_output(&path, &levels).await?;
    }
    server.stop().await?;
    seed.session.stop().await;
    Ok(())
}
