//! Exercise the real child process. The wrapper only counts launches and
//! can close a decoder's command pipe after one successful fragment.

use std::{fs, os::unix::fs::PermissionsExt};

use super::*;

fn instrument(dir: &Path, worker: &str) -> Result<std::path::PathBuf> {
    std::os::unix::fs::symlink(fs::canonicalize(worker)?, dir.join("real-gst"))?;
    let executable = dir.join("logged-gst");
    fs::write(
        &executable,
        r#"#!/bin/sh
set -eu
cd "$(dirname "$0")"
if [ "$#" -eq 0 ]; then
    echo "$$" >> calls
    if [ -f end-after-one ]; then
        rm end-after-one
        IFS= read -r request
        printf '%s\n' "$request" | ./real-gst
        exit
    fi
fi
exec ./real-gst "$@"
"#,
    )?;
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))?;
    Ok(executable)
}

#[tokio::test]
async fn resumes_at_requested_segment_reuses_then_releases_decoder() -> Result<()> {
    let Ok(worker) = std::env::var("CRAB_TEST_GST_WORKER") else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let input = dir.path().join("input.mkv");
    let status = Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x180:r=25",
        ])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000"])
        .args(["-t", "18", "-c:v", "libx264", "-g", "50", "-c:a", "flac"])
        .arg(&input)
        .status()
        .await?;
    assert!(status.success());
    let seed = Seeder::from_files(vec![("input.mkv", tokio::fs::read(input).await?)]).await?;
    let addr = seed.addr.to_string();
    let wrapper = instrument(dir.path(), &worker)?;
    let server = Server::start(
        dir.path(),
        &[
            "--peer",
            &addr,
            "--prisma",
            "--gst",
            "--gst-worker",
            wrapper.to_str().unwrap(),
        ],
    )
    .await?;
    let item = server.upload(seed.torrent.clone()).await?;
    let hash = item["hash"].as_str().unwrap();
    let root = format!("/gst/{hash}");
    let segment = |n: u32| format!("{root}/seg/{n}.m4s?audio=0");
    let calls = || {
        fs::read_to_string(dir.path().join("calls"))
            .unwrap()
            .lines()
            .count()
    };
    server
        .query(
            "/gst/settings",
            json!({
                "action": "set",
                "config": {
                    "SegmentSeconds": 2,
                    "TranscodeH264": true,
                    "HardwareAcceleration": false
                }
            }),
        )
        .await?;
    let master = server
        .get_text(&format!("{root}/master.m3u8?index=1&seconds=4"))
        .await?;
    let variant = master
        .lines()
        .find(|line| line.starts_with("/gst"))
        .unwrap();
    let playlist = server.get_text(variant).await?;
    let init = format!("{root}/init.mp4?audio=0&segment=2");
    assert!(playlist.contains(&format!("#EXT-X-MAP:URI=\"{init}\"")));
    assert!(playlist.contains("#EXT-X-MEDIA-SEQUENCE:2"));
    assert_eq!(calls(), 1, "only the probe should run before init");

    let invalid = server
        .client
        .get(server.url(&format!("{root}/init.mp4?segment=999")))
        .send()
        .await?;
    assert_eq!(invalid.status(), StatusCode::NOT_FOUND);
    assert_eq!(calls(), 1, "invalid positions must not start a decoder");

    let first = segment(2);
    let (header, two) = tokio::try_join!(server.get_bytes(&init), server.get_bytes(&first))?;
    let three = server.get_bytes(&segment(3)).await?;
    assert_eq!(calls(), 2, "one decoder for init and two adjacent segments");

    // A nonsequential miss must seek. Force this worker to exit before its
    // successor is requested, then make sure we recover without a new master.
    fs::write(dir.path().join("end-after-one"), [])?;
    server.get_bytes(&segment(1)).await?;
    assert_eq!(calls(), 3);
    let retry = server.get_bytes(&segment(2)).await?;
    assert_eq!(calls(), 4, "dead decoder must be retried exactly once");
    assert_eq!(server.get_bytes(&segment(2)).await?, retry);
    assert_eq!(calls(), 4);

    server.get_bytes(&segment(3)).await?;
    assert_eq!(calls(), 5);
    tokio::time::sleep(Duration::from_millis(2300)).await;
    server.get_bytes(&segment(4)).await?;
    assert_eq!(calls(), 6, "an idle decoder must expire");
    server.get_bytes(&segment(5)).await?;
    assert_eq!(calls(), 6);

    // Both viewers now want segment 6. Their decoders must stay separate,
    // and only the most recent idle decoder may remain between requests.
    server
        .get_text(&format!("{root}/master.m3u8?index=1&sid=other"))
        .await?;
    server
        .get_bytes(&format!("{root}.other/init.mp4?segment=6"))
        .await?;
    assert_eq!(calls(), 7, "cannot resume a different viewer's decoder");
    server.get_bytes(&segment(6)).await?;
    assert_eq!(calls(), 8, "only one decoder can wait for more requests");
    server.get_bytes(&segment(7)).await?;
    assert_eq!(calls(), 8);

    server
        .get_bytes(&format!("/gst/remove?hash={hash}.other"))
        .await?;
    server
        .get_bytes(&format!("/gst/remove?hash={hash}"))
        .await?;
    assert_eq!(server.app.library.engine.reserved_bytes(), 0);
    server.stop().await?;
    seed.session.stop().await;

    let output = dir.path().join("joined.mp4");
    tokio::fs::write(&output, [&header[..], &two, &three].concat()).await?;
    verify_timing(&output).await?;
    assert_eq!(frame_hashes(&output).await?.len(), 100);
    for part in [three, retry] {
        tokio::fs::write(&output, [&header[..], &part].concat()).await?;
        assert_eq!(frame_hashes(&output).await?.len(), 50);
    }
    Ok(())
}
