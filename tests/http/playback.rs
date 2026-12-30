use super::*;

#[tokio::test]
async fn ram_cache_reserves_256_mib_by_request_and_respects_launch_limits() -> Result<()> {
    use crabserver::metainfo::torrent_envelope;

    // Only the metainfo is needed to exercise the real cache reservation.
    let pieces = "12345678901234567890".repeat(300);
    let info = format!(
        "d6:lengthi{}e4:name8:demo.mp412:piece lengthi{}e6:pieces{}:{pieces}e",
        300 * MIB,
        MIB,
        pieces.len()
    );
    let torrent = torrent_envelope(info.as_bytes(), &[]);
    let dir = tempfile::tempdir()?;
    for (flags, budget) in [
        (&[][..], 256),
        (&["--memory-mib", "32"], 32),
        (&["--memory-mib", "4096"], 4096),
    ] {
        let server = Server::start(dir.path(), flags).await?;
        let library = &server.app.library;
        assert_eq!(library.args.memory_mib, budget);
        if flags.is_empty() {
            assert_eq!(library.settings().cache_size, 64 * MIB);
            server
                .post(
                    "/settings",
                    json!({"action": "set", "sets": {"CacheSize": 256 * MIB}}),
                )
                .await?
                .error_for_status()?;
        }
        assert_eq!(library.settings().cache_size, 256 * MIB);
        let item = server.upload(torrent.clone()).await?;
        let hash = item["hash"].as_str().unwrap();
        let active = library.acquire(hash).await?;
        library.start(&active).await?;
        let expected = u64::from(budget.min(256)) * MIB;
        let report = server
            .query("/cache", json!({"action": "get", "hash": hash}))
            .await?;
        assert_eq!(report["Capacity"], expected);
        assert_eq!(library.engine.reserved_bytes(), expected);
        library.remove(Some(hash), true).await?;
        assert_eq!(library.engine.reserved_bytes(), 0);
        server.stop().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn streaming_api_seek_parallel_and_restart() -> Result<()> {
    let len = (5 * MIB + 777) as usize;
    let seed = Seeder::new(len).await?;
    let dir = tempfile::tempdir()?;
    let peer = seed.addr.to_string();
    let args = ["--memory-mib", "1", "--peer", &peer];
    let server = Server::start(dir.path(), &args).await?;
    let echo = server.client.get(server.url("/echo")).send().await?;
    assert_eq!(echo.content_length(), Some(VERSION.len() as u64));
    assert_eq!(echo.headers()["x-crabserver-version"], VERSION);
    assert_eq!(echo.text().await?, VERSION);
    let version: Value = server
        .client
        .get(server.url("/version"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(version["name"], "CrabServer");
    assert_eq!(version["api"], crabserver::API_VERSION);
    assert_eq!(version["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(VERSION, format!("CrabServer {}", env!("CARGO_PKG_VERSION")));
    let status = server.upload(seed.torrent.clone()).await?;
    let hash = status["hash"].as_str().unwrap().to_owned();
    assert_eq!(status["title"], "Тест №1");
    assert_eq!(status["category"], "movie");
    assert_eq!(status["file_stats"][0]["id"], 1);
    assert_eq!(status["bytes_read"], 0, "uploaded metainfo is local");
    let url = server.url(&format!("/play/{hash}/1"));
    let stream = server.url(&format!("/stream/Demo.mp4?link={hash}&index=1&play"));
    let head = server.client.head(&url).send().await?.error_for_status()?;
    assert_eq!(head.headers()[header::CONTENT_LENGTH], len.to_string());
    assert_eq!(head.headers()[header::CONTENT_TYPE], "video/mp4");
    let etag = head.headers()[header::ETAG].clone();
    assert_eq!(server.app.library.engine.reserved_bytes(), 0);
    assert_eq!(
        server.query("/viewed", json!({"action": "list"})).await?,
        json!([])
    );
    let invalid = server
        .client
        .get(&url)
        .header("Range", "bytes=99999999-")
        .send()
        .await?;
    assert_eq!(invalid.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        invalid.headers()[header::CONTENT_RANGE],
        format!("bytes */{len}")
    );
    let conditional = server
        .client
        .get(&url)
        .header(header::IF_NONE_MATCH, etag)
        .send()
        .await?;
    assert_eq!(conditional.status(), StatusCode::NOT_MODIFIED);

    let (beginning, end) = tokio::try_join!(
        server
            .client
            .get(&stream)
            .header("Range", "bytes=123-200000")
            .send(),
        server
            .client
            .get(&url)
            .header("Range", "bytes=-131077")
            .send(),
    )?;
    assert_eq!(beginning.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        beginning.headers()[header::CONTENT_RANGE],
        format!("bytes 123-200000/{len}")
    );
    assert!(beginning.bytes().await? == data(123, 200001 - 123));
    assert!(end.bytes().await? == data(len - 131077, 131077));
    let file = server
        .client
        .get(&url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    assert!(file == data(0, len));
    let cache = server
        .query("/cache", json!({"action": "get", "hash": hash}))
        .await?;
    assert!(cache["Filled"].as_u64().unwrap() <= MIB);
    assert_eq!(cache["Readers"], json!([]));

    // TorrStream polls between range requests, including after a seek.
    let received: u64 = cache["Pieces"]
        .as_object()
        .unwrap()
        .values()
        .map(|piece| piece["Size"].as_u64().unwrap())
        .sum();
    assert!(received > 0);
    assert_eq!(cache["Torrent"]["preloaded_bytes"], received);
    let status = server
        .query("/torrents", json!({"action": "get", "hash": hash}))
        .await?;
    assert_eq!(status["preloaded_bytes"], 0);

    let report = server
        .query("/cache", json!({"action": "stats", "hash": hash}))
        .await?;
    assert!(report.get("peers").is_none());
    assert_eq!(report["readers"], json!([]));
    assert_eq!(report["cache"]["piece_count"], cache["PiecesCount"]);
    assert_eq!(report["cache"]["piece_size"], cache["PiecesLength"]);
    assert_eq!(report["cache"]["capacity"], cache["Capacity"]);
    assert!(report["cache"]["verified"].as_u64().unwrap() > 0);
    assert!(report["cache"]["groups"].as_array().unwrap().len() <= 512);

    let connections = server
        .query(
            "/cache",
            json!({"action": "stats", "hash": hash, "peers": true}),
        )
        .await?;
    assert!(
        connections["peers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| {
                entry["address"] == peer && entry["received"].as_u64().is_some_and(|n| n > 0)
            })
    );
    assert_eq!(
        server.query("/viewed", json!({"action": "list"})).await?[0]["file_index"],
        1
    );
    server
        .post(
            "/settings",
            json!({"action": "set", "sets": {"TrackTimecode": true}}),
        )
        .await?
        .error_for_status()?;
    server
        .post(
            "/viewed",
            json!({"action": "set", "hash": hash, "file_index": 1, "timecode": 32.25}),
        )
        .await?
        .error_for_status()?;
    let playlist = server
        .client
        .get(server.url(&format!("/playlist?hash={hash}")))
        .send()
        .await?
        .text()
        .await?;
    assert!(playlist.starts_with("#EXTM3U\n#EXTINF:0,Demo.mp4\n"));
    assert!(playlist.contains(&stream));
    server
        .post("/torrents", json!({"action": "drop", "hash": hash}))
        .await?
        .error_for_status()?;
    let inactive = server
        .query("/cache", json!({"action": "stats", "hash": hash}))
        .await?;
    assert_eq!(inactive, json!({"cache": null, "readers": []}));
    assert_eq!(
        server.query("/torrents", json!({"action": "list"})).await?[0]["stat"],
        5
    );
    server.stop().await?;

    let server = Server::start(dir.path(), &args).await?;
    let restored = server
        .query("/torrents", json!({"action": "get", "hash": hash}))
        .await?;
    assert_eq!(restored["file_stats"][0]["id"], 1);
    assert_eq!(restored["bytes_read"], 0, "stored metainfo is local");
    let url = server.url(&format!("/play/{hash}/1"));
    let response = server
        .client
        .get(url)
        .header("Range", "bytes=5-200")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert!(response.bytes().await? == data(5, 196));
    assert_eq!(
        server
            .query("/viewed", json!({"action": "list", "hash": hash}))
            .await?[0]["timecode"],
        32.25
    );
    server
        .post("/torrents", json!({"action": "rem", "hash": hash}))
        .await?
        .error_for_status()?;
    assert_eq!(
        server.query("/torrents", json!({"action": "list"})).await?,
        json!([])
    );
    server.stop().await?;
    seed.session.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn magnet_reports_peer_metadata_before_crabindex_opens_a_file() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let seed = Seeder::new(MIB as usize).await?;
    let meta = crabserver::metainfo::Metadata::parse(seed.torrent.clone())?;
    let hash = &meta.hash;
    let server = Server::start(dir.path(), &["--peer", &seed.addr.to_string()]).await?;
    let added = server
        .query(
            "/torrents",
            json!({
                "action": "add",
                "link": format!("magnet:?xt=urn:btih:{hash}"),
                "category": "crabindex",
                "save_to_db": false
            }),
        )
        .await?;
    assert_eq!(added["hash"], *hash);
    let active = server.app.library.active(hash).unwrap();
    tokio::time::timeout(Duration::from_secs(8), active.metadata()).await??;
    let get = || server.query("/torrents", json!({"action": "get", "hash": hash}));
    let info_len = meta.info_bytes().len() as u64;
    for _ in 0..2 {
        let status = get().await?;
        assert_eq!(status["category"], "crabindex");
        assert_eq!(status["file_stats"][0]["id"], 1);
        assert_eq!(status["bytes_read"], info_len);
        assert_eq!(status["bytes_read_data"], 0);
        assert_eq!(status["bytes_read_useful_data"], 0);
        assert_eq!(status["loaded_size"], 0);
        assert_eq!(status["connected_seeders"], 0);
        assert!(active.live().is_none());
    }

    let response = server
        .client
        .get(server.url(&format!("/play/{hash}/1")))
        .header("Range", "bytes=0-127")
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(response.bytes().await?, data(0, 128));
    let status = get().await?;
    let media = status["bytes_read_data"].as_u64().unwrap();
    assert!(media >= 128);
    assert_eq!(status["bytes_read"], info_len + media);
    server.stop().await?;
    seed.session.stop().await;
    Ok(())
}

#[cfg(not(feature = "external-media"))]
#[tokio::test]
async fn direct_only_build_rejects_external_transcoding() -> Result<()> {
    for mode in ["--hls", "--gst"] {
        let dir = tempfile::tempdir()?;
        let result = Server::start(dir.path(), &[mode]).await;
        let Some(error) = result.err() else {
            anyhow::bail!("unexpected support for {mode}");
        };
        assert!(error.to_string().contains("external media tools"));
    }
    Ok(())
}

#[cfg(not(any(feature = "external-media", target_os = "android")))]
#[tokio::test]
async fn direct_only_build_reports_limits_without_an_external_probe() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let server = Server::start(dir.path(), &["--max-readers", "48"]).await?;
    for (path, field, expected) in [
        ("/ffp/status", "available", json!(false)),
        ("/version", "max_readers", json!(48)),
    ] {
        let info = server
            .client
            .get(server.url(path))
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        assert_eq!(info[field], expected);
    }
    server.stop().await
}

#[cfg(any(feature = "external-media", target_os = "android"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inspect_real_mp4_through_seekable_loopback() -> Result<()> {
    for bin in ["ffmpeg", "ffprobe"] {
        if std::process::Command::new(bin)
            .arg("-version")
            .output()
            .is_err()
        {
            eprintln!("optional tool {bin} unavailable");
            return Ok(());
        }
    }
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("short.mp4");
    let success = tokio::process::Command::new("ffmpeg")
        .args([
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x180:rate=24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=444",
            "-t",
            "2",
            "-c:v",
            "mpeg4",
            "-c:a",
            "aac",
        ])
        .arg(&path)
        .status()
        .await?;
    assert!(success.success());
    let seed = Seeder::serve(tokio::fs::read(path).await?).await?;
    let server = Server::start(dir.path(), &["--peer", &seed.addr.to_string()]).await?;
    let probe = server
        .client
        .get(server.url("/ffp/status"))
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    assert_eq!(probe["available"], true);
    let status = server.upload(seed.torrent.clone()).await?;
    let hash = status["hash"].as_str().unwrap();
    let result = server
        .client
        .get(server.url(&format!("/ffp/{hash}/1")))
        .send()
        .await?;
    let data: Value = result.json().await?;
    assert_eq!(data["streams"][0]["codec_type"], "video", "{data}");
    assert_eq!(data["streams"][1]["codec_name"], "aac");
    assert!(server.app.library.store.viewed(Some(hash))?.is_empty());
    server.stop().await?;
    seed.session.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prisma_address_magnet_preload_and_play() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let seed = Seeder::new(4 * MIB as usize + 991).await?;
    let server = Server::start(
        dir.path(),
        &[
            "--prisma",
            "--memory-mib",
            "1",
            "--peer",
            &seed.addr.to_string(),
        ],
    )
    .await?;
    let origin = "http://prisma.ws";
    let get = |path: &str| server.client.get(server.url(path)).header("Origin", origin);
    let post = |path: &str, body: Value| {
        server
            .client
            .post(server.url(path))
            .header("Origin", origin)
            .header(
                "Content-Type",
                "application/x-www-form-urlencoded; charset=UTF-8",
            )
            .body(body.to_string())
    };
    let root = get("/").send().await?;
    assert_eq!(root.status(), StatusCode::OK);
    assert_eq!(root.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], origin);
    let settings = post("/settings", json!({"action": "get"})).send().await?;
    assert_eq!(settings.status(), StatusCode::OK);
    assert_eq!(settings.json::<Value>().await?["CacheSize"], 64 * MIB);
    assert_eq!(
        get("/gst/echo").send().await?.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get("/shutdown").send().await?.status(),
        StatusCode::FORBIDDEN
    );
    let meta = crabserver::metainfo::Metadata::parse(seed.torrent.clone())?;
    let hash = &meta.hash;
    let add = post(
        "/torrents",
        json!({
            "action": "add",
            "link": format!("magnet:?xt=urn:btih:{hash}"),
            "title": "PRISMA",
            "poster": null,
            "data": "{\"prisma\":true}",
            "category": "movie",
            "save_to_db": false
        }),
    )
    .send()
    .await?
    .error_for_status()?
    .json::<Value>()
    .await?;
    assert_eq!(add["hash"], *hash);
    let poll = async {
        loop {
            let item = post("/torrents", json!({"action": "get", "hash": hash}))
                .send()
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            if !item["file_stats"].is_null() {
                return Ok::<_, anyhow::Error>(item);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let item = tokio::time::timeout(Duration::from_secs(8), poll).await??;
    assert_eq!(item["file_stats"][0]["path"], "Demo.mp4");
    let path = format!("/stream/Demo.mp4?link={hash}&index=1&");
    let mut progress = get(&format!("{path}preload"))
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    let wait = async {
        for _ in 0..50 {
            if progress["stat"] == 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            progress = get(&format!("{path}stat"))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
        }
        Ok::<(), anyhow::Error>(())
    };
    wait.await?;
    assert_eq!(progress["stat"], 3, "{progress}");
    assert_eq!(progress["preloaded_bytes"], MIB / 2);
    assert_eq!(progress["preload_size"], MIB / 2);
    let cache = server
        .query("/cache", json!({"action": "get", "hash": hash}))
        .await?;
    assert!(cache["Filled"].as_u64().unwrap() >= MIB / 2);
    assert_eq!(cache["Torrent"]["preloaded_bytes"], MIB / 2);

    // Read beyond the warm window. Only the cache counter should grow.
    let play = get(&format!("{path}play"))
        .header("Range", "bytes=10-800000")
        .send()
        .await?;
    assert_eq!(play.status(), StatusCode::PARTIAL_CONTENT);
    assert!(play.bytes().await? == data(10, 799991));
    let cache = server
        .query("/cache", json!({"action": "get", "hash": hash}))
        .await?;
    assert!(cache["Torrent"]["preloaded_bytes"].as_u64().unwrap() > MIB / 2);
    let status: Value = get(&format!("{path}stat")).send().await?.json().await?;
    assert_eq!(status["preloaded_bytes"], MIB / 2);

    let viewed = post(
        "/viewed",
        json!({
            "action": "set",
            "hash": hash,
            "file_index": 1,
            "timecode": 16.5
        }),
    )
    .send()
    .await?
    .error_for_status()?
    .json::<Value>()
    .await?;
    assert_eq!(viewed["ok"], true);
    post("/torrents", json!({"action": "drop", "hash": hash}))
        .send()
        .await?
        .error_for_status()?;
    assert!(server.app.library.list().is_empty());
    server.stop().await?;
    seed.session.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multiple_episodes_webdav_subtitles_and_disk_cache() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let subtitle = "1\n00:00:01,000 --> 00:00:02,000\nПривет, эпизод 2!\n";
    let seed = Seeder::from_files(vec![
        ("Season/S01E10.mp4", data(33, 2_000_017)),
        ("Season/S01E2.mp4", data(57, 1_000_031)),
        ("Season/S01E2.rus.srt", subtitle.as_bytes().to_owned()),
        (
            "Season/S01E10.eng.srt",
            b"1\n00:00:00,000 --> 00:00:01,000\nHi\n".to_vec(),
        ),
    ])
    .await?;
    let server = Server::start(dir.path(), &["--webdav", "--peer", &seed.addr.to_string()]).await?;
    server
        .post(
            "/settings",
            json!({
                "action": "set",
                "sets": {"UseDisk": true, "CacheSize": 524288, "MergeAllM3U": true}
            }),
        )
        .await?
        .error_for_status()?;
    let torrent = server.upload(seed.torrent.clone()).await?;
    let hash = torrent["hash"].as_str().unwrap();
    let files = torrent["file_stats"].as_array().unwrap();
    assert_eq!(files.len(), 4);
    assert_eq!(files[0]["path"], "Demo/Season/S01E2.mp4");
    assert_eq!(files[2]["path"], "Demo/Season/S01E10.eng.srt");
    let dav = |path: &str| {
        server
            .client
            .request(
                reqwest::Method::from_bytes(b"PROPFIND").unwrap(),
                server.url(path),
            )
            .header("Depth", "1")
            .body(r#"<D:propfind xmlns:D="DAV:"><D:allprop/></D:propfind>"#)
    };
    let categories = dav("/dav/").send().await?;
    assert_eq!(categories.status(), StatusCode::MULTI_STATUS);
    assert_eq!(torrent["category"], "tv");
    assert!(categories.text().await?.contains("/dav/tv/"));
    let folder = "/dav/tv/Тест%20№1/Season/";
    let listing = dav(folder).send().await?;
    assert_eq!(listing.status(), StatusCode::MULTI_STATUS);
    let xml = listing.text().await?;
    assert!(xml.contains("S01E2.rus.srt"));
    assert!(xml.contains("S01E10.mp4"));
    let video = format!("{folder}S01E10.mp4");
    let bytes = server
        .client
        .get(server.url(&video))
        .header("Range", "bytes=1000000-2000016")
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    assert!(bytes == data(1_000_033, 1_000_017));
    assert_eq!(
        server
            .client
            .delete(server.url(&video))
            .send()
            .await?
            .status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    let tracks = server
        .client
        .get(server.url(&format!("/subs/{hash}/1")))
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    assert_eq!(tracks.as_array().unwrap().len(), 1, "{tracks}");
    assert_eq!(tracks[0]["lang"], "ru");
    let vtt = server
        .client
        .get(server.url(tracks[0]["url"].as_str().unwrap()))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    assert!(vtt.starts_with("WEBVTT") && vtt.contains("Привет, эпизод 2!"));
    let response = server
        .client
        .get(server.url(&format!("/play/{hash}/1")))
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    assert!(response == data(57, 1_000_031));
    let playlist = server
        .client
        .get(server.url("/playlistall/all.m3u"))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    assert_eq!(playlist.matches("#EXTINF").count(), 2);
    assert!(playlist.contains("#EXTVLCOPT:input-slave="));
    assert_eq!(server.app.library.engine.reserved_bytes(), 0);
    assert!(server.app.library.cache_bytes() <= 524288);
    server.stop().await?;
    seed.session.stop().await;
    assert_eq!(std::fs::read_dir(dir.path().join("cache"))?.count(), 0);
    Ok(())
}

async fn assert_capacity_failure(
    server: &Server,
    response: Response,
    message: &str,
    reason: &str,
) -> Result<()> {
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let error = response.json::<Value>().await?;
    assert_eq!(error["error"], message);
    let report = server
        .client
        .get(server.url("/waf/activity?limit=1"))
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    assert_eq!(report["events"][0]["status"], 503);
    assert_eq!(report["events"][0]["reason"], reason);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reader_limit_is_reported_and_recovers_after_a_player_closes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let seed = Seeder::new(2 * MIB as usize).await?;
    let server = Server::start(
        dir.path(),
        &["--max-readers", "1", "--peer", &seed.addr.to_string()],
    )
    .await?;
    let status = server.upload(seed.torrent.clone()).await?;
    let hash = status["hash"].as_str().unwrap();
    let library = &server.app.library;
    let active = library.active(hash).unwrap();
    let meta = active.metadata().await?;
    let file = meta.file(1).unwrap();
    let live = library.start(&active).await?;
    let reader = live.reader(file, 0, file.length).await?;
    let url = server.url(&format!("/play/{hash}/1"));
    let seek = || server.client.get(&url).header("Range", "bytes=128-383");

    assert_capacity_failure(
        &server,
        seek().send().await?,
        "server reader limit reached",
        "reader_limit",
    )
    .await?;
    let info = server.client.get(server.url("/version")).send().await?;
    let info = info.error_for_status()?.json::<Value>().await?;
    assert_eq!(info["active_readers"], 1);
    assert_eq!(info["max_readers"], 1);

    drop(reader);
    let response = seek().send().await?;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.bytes().await?[..], data(128, 256));
    assert_eq!(library.engine.active_readers(), 0);
    drop(live);
    drop(active);
    server.stop().await?;
    seed.session.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn switch_between_saved_torrents_with_one_cache_slot() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let len = (2 * MIB + 123) as usize;
    let first = Seeder::new(len).await?;
    let second = Seeder::from_files(vec![("S2.mp4", data(9, len))]).await?;
    let server = Server::start(
        dir.path(),
        &[
            "--memory-mib",
            "1",
            "--peer",
            &first.addr.to_string(),
            "--peer",
            &second.addr.to_string(),
        ],
    )
    .await?;
    let a = server.upload(first.torrent.clone()).await?;
    let b = server.upload(second.torrent.clone()).await?;
    // Holding the first stream prevents eviction. Once it closes, the same
    // budget must be enough to switch between the two cached titles.
    let library = &server.app.library;
    let active = library.active(a["hash"].as_str().unwrap()).unwrap();
    let live = library.start(&active).await?;
    let url = server.url(&format!("/play/{}/1", b["hash"].as_str().unwrap()));
    assert_capacity_failure(
        &server,
        server.client.get(url).send().await?,
        "memory cache budget exhausted",
        "cache_budget",
    )
    .await?;
    drop(live);
    drop(active);

    for (offset, item) in [(0, &a), (9, &b), (0, &a), (9, &b)] {
        let hash = item["hash"].as_str().unwrap();
        let result = server
            .client
            .get(server.url(&format!("/play/{hash}/1")))
            .header("Range", "bytes=0-65535")
            .send()
            .await?;
        assert_eq!(
            result.status(),
            StatusCode::PARTIAL_CONTENT,
            "{}",
            result.text().await?
        );
        assert!(result.bytes().await? == data(offset, 65536));
        assert!(server.app.library.engine.reserved_bytes() <= MIB);
    }
    server.stop().await?;
    first.session.stop().await;
    second.session.stop().await;
    Ok(())
}
