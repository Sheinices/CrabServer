use super::*;

const PIECE: usize = 64 * 1024;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn playback_cache_uses_the_original_file_order_without_exposing_other_files() -> Result<()> {
    let len = PIECE * 5 + 1337;
    let seed = Seeder::from_files(vec![
        ("S01E10.mkv", data(88, PIECE * 9 + 25)),
        ("S01E2.mkv", data(0, len)),
    ])
    .await?;
    let dir = tempfile::tempdir()?;
    let server = Server::start(
        dir.path(),
        &["--memory-mib", "1", "--peer", &seed.addr.to_string()],
    )
    .await?;
    let status = server.upload(seed.torrent.clone()).await?;
    let hash = status["hash"].as_str().unwrap();
    warm(&server, hash, 1).await?;
    let report = server
        .query(
            "/cache",
            json!({"action":"get","hash":hash,"playback_file":1}),
        )
        .await?;
    assert_eq!(report["Server"], VERSION);
    assert_eq!(report["FileId"], 1);
    assert_eq!(report["FileLength"], len);
    assert_eq!(report["Ranges"], json!([[0, len]]));
    assert_eq!(report["Truncated"], false);
    assert!(report["Ahead"].is_null());
    assert!(report["Torrent"]["active_peers"].is_number());
    assert!(report["Torrent"].get("file_stats").is_none());
    assert!(report.get("Pieces").is_none());
    assert!(!report.to_string().contains("S01E10"));
    let other = server
        .query(
            "/cache",
            json!({"action":"get","hash":hash,"playback_file":2}),
        )
        .await?;
    // Directory enumeration order is platform-dependent. Whichever file
    // comes first, only the part of the shared piece inside file 2 counts.
    let meta = crabserver::metainfo::Metadata::parse(seed.torrent.clone())?;
    let shared = if meta.file(2).unwrap().offset == 0 {
        [PIECE * 9, PIECE * 9 + 25]
    } else {
        [0, PIECE - 1337]
    };
    assert_eq!(other["Ranges"], json!([shared]));
    server.stop().await?;
    seed.session.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parked_preload_keeps_filling_after_the_first_batch_of_tiny_pieces() -> Result<()> {
    let size = 5 * MIB as usize + 19;
    let files = vec![("short.mkv", data(0, size))];
    let seed = Seeder::with_piece_length(files, 16 * 1024).await?;
    let dir = tempfile::tempdir()?;
    let server = Server::start(
        dir.path(),
        &["--memory-mib", "4", "--peer", &seed.addr.to_string()],
    )
    .await?;
    let status = server.upload(seed.torrent.clone()).await?;
    let hash = status["hash"].as_str().unwrap();
    // Both readers stay at their initial offsets. Completion of a batch
    // must wake the peer without a seek or the five-second idle timer.
    let result = warm(&server, hash, 1).await?;
    assert_eq!(result["preload_size"], 2 * MIB);
    assert_eq!(result["preloaded_bytes"], 2 * MIB);
    server.stop().await?;
    seed.session.stop().await;
    Ok(())
}

async fn warm(server: &Server, hash: &str, index: usize) -> Result<Value> {
    warm_with(server, hash, index, "preload").await
}

async fn warm_with(server: &Server, hash: &str, index: usize, mut op: &str) -> Result<Value> {
    let path = server.url(&format!("/stream?link={hash}&index={index}"));
    for _ in 0..150 {
        let response = server
            .client
            .get(format!("{path}&{op}"))
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        if response["stat"] == 3 {
            assert_ne!(response["preload_size"], 0, "{response}");
            assert_eq!(response["preloaded_bytes"], response["preload_size"]);
            return Ok(response);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        op = "stat";
    }
    anyhow::bail!("preload did not finish")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn external_preload_warms_the_header_and_index_without_changing_normal_playback() -> Result<()>
{
    let length = 16 * MIB;
    let seed = Seeder::with_piece_length(
        vec![("movie.mkv", data(0, length as usize))],
        2 * MIB as u32,
    )
    .await?;
    let dir = tempfile::tempdir()?;
    let server = Server::start(
        dir.path(),
        &["--memory-mib", "32", "--peer", &seed.addr.to_string()],
    )
    .await?;
    let status = server.upload(seed.torrent.clone()).await?;
    let hash = status["hash"].as_str().unwrap();
    let configure = |adaptive: bool, percent: u32| {
        server.post(
            "/settings",
            json!({
                "action": "set",
                "sets": {"AdaptivePreload": adaptive, "PreloadCache": percent}
            }),
        )
    };

    configure(true, 50).await?.error_for_status()?;
    let short = warm_with(&server, hash, 1, "preload=external").await?;
    assert_eq!(short["preload_size"], 8 * MIB);
    let cache = server
        .query(
            "/cache",
            json!({"action": "get", "hash": hash, "playback_file": 1}),
        )
        .await?;
    assert_eq!(cache["Ranges"], json!([[0, 6 * MIB], [14 * MIB, length]]));
    assert_eq!(cache["Capacity"], length);

    // The short warmup must not redefine the configured target for this file.
    let full = warm(&server, hash, 1).await?;
    assert_eq!(full["preload_size"], length);
    configure(false, 50).await?.error_for_status()?;
    let fixed = warm_with(&server, hash, 1, "preload=external").await?;
    assert_eq!(fixed["preload_size"], length);
    configure(true, 10).await?.error_for_status()?;
    let small = warm_with(&server, hash, 1, "preload=external").await?;
    assert_eq!(small["preload_size"], 32 * MIB / 10);

    configure(true, 0).await?.error_for_status()?;
    let disabled = server
        .client
        .get(server.url(&format!("/stream?link={hash}&index=1&preload=external")))
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    assert_eq!(disabled["stat"], 3);
    assert_eq!(disabled["preload_size"], 0);
    server.stop().await?;
    seed.session.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn playing_another_episode_releases_parked_preload_windows() -> Result<()> {
    // Deliberately put the file boundary in the middle of a piece.
    let len = PIECE * 13 + 937;
    let seed = Seeder::from_files(vec![
        ("S01E01.mkv", data(0, len)),
        ("S01E02.mkv", data(88, len)),
    ])
    .await?;
    let dir = tempfile::tempdir()?;
    let server = Server::start(
        dir.path(),
        &["--memory-mib", "1", "--peer", &seed.addr.to_string()],
    )
    .await?;
    let status = server.upload(seed.torrent.clone()).await?;
    let hash = status["hash"].as_str().unwrap();
    for slots in [1, 2, 4, 8] {
        let capacity = PIECE * slots;
        server
            .post(
                "/settings",
                json!({
                    "action": "set",
                    "sets": {
                        "CacheSize": capacity,
                        "PreloadCache": 100,
                        "TorrentDisconnectTimeout": 4
                    }
                }),
            )
            .await?
            .error_for_status()?;
        for (previous, next, offset) in [(1, 2, 88), (2, 1, 0)] {
            warm(&server, hash, previous).await?;
            let result = server
                .client
                .get(server.url(&format!("/stream?link={hash}&index={next}&play")))
                .send()
                .await?;
            assert_eq!(
                result.status(),
                StatusCode::OK,
                "cache of {slots} pieces, episode {next}: {}",
                result.text().await?
            );
            assert!(result.bytes().await? == data(offset, len));
            let cache = server
                .query("/cache", json!({"action": "get", "hash": hash}))
                .await?;
            assert!(cache["Filled"].as_u64().unwrap() <= capacity as u64);
            assert_eq!(cache["Readers"], json!([]));
        }
    }

    server.stop().await?;
    seed.session.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_timeout_releases_preloaded_torrent_but_preserves_saved_record() -> Result<()> {
    let seed = Seeder::new(PIECE * 30 + 111).await?;
    let dir = tempfile::tempdir()?;
    let server = Server::start(
        dir.path(),
        &["--memory-mib", "1", "--peer", &seed.addr.to_string()],
    )
    .await?;
    server
        .post(
            "/settings",
            json!({"action": "set", "sets": {"TorrentDisconnectTimeout": 1}}),
        )
        .await?
        .error_for_status()?;
    let status = server.upload(seed.torrent.clone()).await?;
    let hash = status["hash"].as_str().unwrap();
    warm(&server, hash, 1).await?;
    let library = &server.app.library;
    assert_eq!(library.engine.reserved_bytes(), MIB);
    server.app.maintain().await;
    assert!(library.cache_bytes() > 0);
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_millis(370)).await;
        server
            .query(
                "/cache",
                json!({"action":"get", "hash":hash, "playback_file":1}),
            )
            .await?;
    }
    server.app.maintain().await;
    assert_eq!(library.engine.reserved_bytes(), 0);
    assert_eq!(library.cache_bytes(), 0);
    assert!(library.status(hash).unwrap().in_database());
    server.stop().await?;
    seed.session.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn next_episode_survives_seeking_while_current_reader_stays_first() -> Result<()> {
    let len = PIECE * 31 + 503;
    let seed = Seeder::from_files(vec![
        ("S01E01.mkv", data(0, len)),
        ("S01E02.mkv", data(77, len)),
    ])
    .await?;
    let dir = tempfile::tempdir()?;
    let server = Server::start(
        dir.path(),
        &["--memory-mib", "1", "--peer", &seed.addr.to_string()],
    )
    .await?;
    server
        .post(
            "/settings",
            json!({
                "action": "set",
                "sets": {"PreloadCache": 25, "ReaderReadAHead": 20}
            }),
        )
        .await?
        .error_for_status()?;
    let status = server.upload(seed.torrent.clone()).await?;
    let hash = status["hash"].as_str().unwrap();
    let library = &server.app.library;
    let active = library.active(hash).unwrap();
    let meta = active.metadata().await?;
    let first = meta.file(1).unwrap();
    let live = library.start(&active).await?;

    // Keep an actual stream open as a player would near the end of an episode.
    let mut reader = live.reader(first, 0, first.length).await?;
    let mut chunk = [0; 1024];
    reader.read(&mut chunk).await?;
    let stats = warm(&server, hash, 2).await?;
    assert_eq!(stats["preload_size"], MIB / 4);
    assert_eq!(live.readers().len(), 3);
    drop(reader);

    // Reopen the current episode at a new position, with both preload
    // windows for the next one still registered before the foreground reader.
    active.prepare_reader(&live, Some(1));
    let offset = PIECE * 15 + 1;
    let mut seek = live.reader(first, offset as u64, 65536).await?;
    assert_eq!(seek.read(&mut chunk).await?, chunk.len());
    assert_eq!(chunk.as_slice(), data(offset, chunk.len()));
    let cache = server
        .query("/cache", json!({"action": "get", "hash": hash}))
        .await?;
    let readers = cache["Readers"].as_array().unwrap();
    assert_eq!(readers.len(), 3);
    assert_eq!(
        readers[0]["Reader"],
        (first.offset + offset as u64) / PIECE as u64
    );
    assert_eq!(cache["Torrent"]["preloaded_bytes"], MIB / 4);
    drop(seek);

    let result = server
        .client
        .get(server.url(&format!("/play/{hash}/2")))
        .header("Range", "bytes=0-4095")
        .send()
        .await?
        .error_for_status()?;
    assert!(result.bytes().await? == data(77, 4096));
    assert!(live.readers().is_empty());
    assert!(library.cache_bytes() <= MIB);
    server.stop().await?;
    seed.session.stop().await;
    Ok(())
}
