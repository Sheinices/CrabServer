use super::*;

async fn settings(server: &Server) -> Result<Value> {
    Ok(serde_json::from_slice(
        &server.get_bytes("/gst/settings").await?,
    )?)
}

#[tokio::test]
async fn native_settings_merge_validate_persist_and_reset() -> Result<()> {
    let Ok(worker) = std::env::var("CRAB_TEST_GST_WORKER") else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let args = [
        "--gst",
        "--gst-worker",
        worker.as_str(),
        "--prisma",
        "--player-origin",
        "http://prisma.ws",
    ];
    let server = Server::start(dir.path(), &args).await?;
    let initial = settings(&server).await?;
    let defaults = &initial["defaults"];
    assert_eq!(defaults, &initial["config"]);
    assert_eq!(defaults["TranscodeH265"], false);
    assert_eq!(defaults["HDRToSDR"], false);
    assert_eq!(defaults["GPUToneMapping"], false);
    assert_eq!(defaults["DownmixCompensation"], true);
    assert_eq!(defaults["Source"], "stream");
    assert!(initial["runtime"]["worker"].is_string());

    let changes = json!({
        "MaxTasks": 0,
        "SegmentDiff": 0,
        "AACChannels": 0,
        "DownmixCompensation": false,
        "AACSamplerate": 44100,
        "MaxVideoHeight": 2160,
        "TranscodeH265": true,
        "TranscodeAV1": true,
        "TranscodeVP9": false,
        "TranscodeVP8": false,
        "TranscodeAVI": false,
        "Source": "play"
    });
    server
        .query("/gst/settings", json!({"action": "set", "config": changes}))
        .await?;
    let remote = server
        .client
        .get(server.url("/gst/settings"))
        .header("Origin", "http://prisma.ws")
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    assert!(remote.get("runtime").is_none());
    let remote_write = server
        .client
        .post(server.url("/gst/settings"))
        .header("Origin", "http://prisma.ws")
        .json(&json!({"config": {"AACBitrateKbps": 256}}))
        .send()
        .await?;
    assert_eq!(remote_write.status(), StatusCode::FORBIDDEN);
    let mut expected = defaults.clone();
    for (name, value) in changes.as_object().unwrap() {
        expected[name] = value.clone();
    }
    assert_eq!(settings(&server).await?["config"], expected);
    server
        .query("/gst/settings", json!({"config": {"AACBitrateKbps": 256}}))
        .await?;
    expected["AACBitrateKbps"] = json!(256);
    assert_eq!(settings(&server).await?["config"], expected);

    for invalid in [
        json!({"MaxTasks": 9}),
        json!({"SegmentDiff": 121}),
        json!({"Source": "https://example.org"}),
        json!({"MaxVideoHeight": 480}),
        json!({"AACChannels": 9}),
        json!({"DownmixCompensation": "false"}),
        json!({"AACSamplerate": 192001}),
        json!({"TranscodeAV1": "false"}),
    ] {
        let response = server
            .post("/gst/settings", json!({"config": invalid}))
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{invalid}");
    }
    let missing = format!("/gst/{}/master.m3u8?index=1", "f".repeat(40));
    let response = server.client.get(server.url(&missing)).send().await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    server.stop().await?;

    let server = Server::start(dir.path(), &args).await?;
    assert_eq!(settings(&server).await?["config"], expected);
    server
        .query("/gst/settings", json!({"action": "def"}))
        .await?;
    assert_eq!(&settings(&server).await?["config"], defaults);
    server.stop().await?;
    Ok(())
}
