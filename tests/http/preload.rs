use super::*;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::{Instant, sleep, timeout},
};

#[path = "../common/peer.rs"]
mod peer;

use peer::{BLOCK, PIECE, block_message, connect, connect_with_window, piece_message, send_block};

async fn request_first_piece(listener: &TcpListener, id: u8) -> Result<TcpStream> {
    let mut stream = connect(listener, id, 0x80).await?;
    for offset in (0..PIECE).step_by(BLOCK) {
        assert_eq!(block_message(&mut stream, 6).await?, (0, offset));
    }
    Ok(stream)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn smart_start_waits_for_a_stall_and_stops_after_a_bad_hash() -> Result<()> {
    let seed = Seeder::new(2 * PIECE).await?;
    seed.session.stop().await;
    let dir = tempfile::tempdir()?;
    let bad = TcpListener::bind("127.0.0.1:0").await?;
    let good = TcpListener::bind("127.0.0.1:0").await?;
    let server = Server::start(
        dir.path(),
        &[
            "--webdav",
            "--peer",
            &bad.local_addr()?.to_string(),
            "--peer",
            &good.local_addr()?.to_string(),
        ],
    )
    .await?;
    let settings = server.query("/settings", json!({"action": "get"})).await?;
    assert_eq!(settings["SmartStart"], false);
    assert_eq!(settings["ResponsiveMode"], false);
    server
        .post(
            "/settings",
            json!({"action": "set", "sets": {"SmartStart": true}}),
        )
        .await?
        .error_for_status()?;
    let item = server.upload(seed.torrent).await?;
    let hash = item["hash"].as_str().unwrap();
    let url = server.url(&format!("/play/{hash}/1"));
    let range = |url: &str| {
        let request = server
            .client
            .get(url)
            .header(header::RANGE, "bytes=0-32767");
        tokio::spawn(request.send())
    };
    timeout(Duration::from_secs(8), async {
        let started = Instant::now();
        let first = range(&url);
        let mut peer = request_first_piece(&bad, 53).await?;
        send_block(&mut peer, 0, 0).await?;
        let mut dav = range(&server.url("/dav/movie/Тест%20№1/Demo.mp4"));
        let mut response = first.await??.error_for_status()?;
        assert!(started.elapsed() >= Duration::from_secs(1));
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        let mut prefix = Vec::new();
        while prefix.len() < BLOCK {
            prefix.extend_from_slice(&response.chunk().await?.unwrap());
        }
        assert_eq!(prefix, data(0, BLOCK));

        let cache = server
            .query("/cache", json!({"action": "get", "hash": hash}))
            .await?;
        assert_eq!(cache["Torrent"]["preloaded_bytes"], BLOCK);
        assert_eq!(cache["Torrent"]["loaded_size"], 0);

        // WebDAV must wait even before the first hash error.
        assert!(timeout(Duration::from_millis(300), &mut dav).await.is_err());
        assert_eq!(
            server
                .app
                .library
                .status(hash)
                .unwrap()
                .transfer
                .loaded_size,
            0
        );

        // Leave the next block missing until the bad piece is complete.
        // Neither the current reader nor a later one may use the fallback again.
        let mut corrupt = piece_message(0, 2 * BLOCK);
        corrupt[13] ^= 1;
        peer.write_all(&corrupt).await?;
        send_block(&mut peer, 0, 3 * BLOCK).await?;
        send_block(&mut peer, 0, BLOCK).await?;
        peer.read_to_end(&mut Vec::new()).await?;

        let mut replacement = request_first_piece(&good, 54).await?;
        let mut next = range(&url);
        send_block(&mut replacement, 0, 0).await?;
        send_block(&mut replacement, 0, BLOCK).await?;
        tokio::select! {
            _ = sleep(Duration::from_millis(1300)) => {}
            _ = response.chunk() => panic!("old stream used an unverified replacement"),
            _ = &mut next => panic!("new stream used an unverified replacement"),
            _ = &mut dav => panic!("WebDAV used a partial piece"),
        }
        send_block(&mut replacement, 0, 2 * BLOCK).await?;
        send_block(&mut replacement, 0, 3 * BLOCK).await?;
        assert_eq!(response.bytes().await?, data(BLOCK, BLOCK));
        for reply in [next.await??, dav.await??] {
            assert_eq!(reply.status(), StatusCode::PARTIAL_CONTENT);
            assert_eq!(reply.bytes().await?, data(0, 2 * BLOCK));
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    server.stop().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn smart_start_reassigns_a_stalled_block_before_downloading_more_of_the_piece() -> Result<()>
{
    let seed = Seeder::new(2 * PIECE).await?;
    seed.session.stop().await;
    let dir = tempfile::tempdir()?;
    let stalled = TcpListener::bind("127.0.0.1:0").await?;
    let helper = TcpListener::bind("127.0.0.1:0").await?;
    let server = Server::start(
        dir.path(),
        &[
            "--peer",
            &stalled.local_addr()?.to_string(),
            "--peer",
            &helper.local_addr()?.to_string(),
        ],
    )
    .await?;
    server
        .post(
            "/settings",
            json!({"action": "set", "sets": {"SmartStart": true}}),
        )
        .await?
        .error_for_status()?;
    let item = server.upload(seed.torrent).await?;
    let hash = item["hash"].as_str().unwrap();
    let url = server.url(&format!("/play/{hash}/1"));
    let request = server.client.get(url).header(header::RANGE, "bytes=0-31");
    timeout(Duration::from_secs(6), async {
        let mut response = tokio::spawn(request.send());
        let mut slow = connect_with_window(&stalled, 58, 0x80, Some(1)).await?;
        assert_eq!(block_message(&mut slow, 6).await?, (0, 0));
        assert!(
            timeout(Duration::from_millis(1300), &mut response)
                .await
                .is_err()
        );

        // The helper has one slot. Its first request must unblock playback.
        let mut fast = connect_with_window(&helper, 59, 0x80, Some(1)).await?;
        assert_eq!(block_message(&mut fast, 6).await?, (0, 0));
        assert_eq!(block_message(&mut slow, 8).await?, (0, 0));
        send_block(&mut fast, 0, 0).await?;
        let reply = response.await??;
        assert_eq!(reply.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(reply.bytes().await?, data(0, 32));
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    server.stop().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn short_video_probe_reuses_the_header_without_blocking_a_seek() -> Result<()> {
    let seed = Seeder::new(2 * PIECE).await?;
    seed.session.stop().await;
    for seek in [false, true] {
        let dir = tempfile::tempdir()?;
        let peer = TcpListener::bind("127.0.0.1:0").await?;
        let server =
            Server::start(dir.path(), &["--peer", &peer.local_addr()?.to_string()]).await?;
        let settings = json!({"SmartStart": true, "CacheSize": PIECE});
        server
            .post("/settings", json!({"action": "set", "sets": settings}))
            .await?
            .error_for_status()?;
        let item = server.upload(seed.torrent.clone()).await?;
        let hash = item["hash"].as_str().unwrap();
        let url = server.url(&format!("/play/{hash}/1"));
        let range = |start: usize, len: usize| {
            let value = format!("bytes={start}-{}", start + len - 1);
            tokio::spawn(server.client.get(&url).header(header::RANGE, value).send())
        };
        timeout(Duration::from_secs(5), async {
            // WebKit checks two bytes before opening the actual video stream.
            let probe = range(0, 2);
            let mut source = connect(&peer, 55, 0xc0).await?;
            for offset in (0..PIECE).step_by(BLOCK) {
                assert_eq!(block_message(&mut source, 6).await?, (0, offset));
            }
            send_block(&mut source, 0, 0).await?;
            assert_eq!(probe.await??.bytes().await?, data(0, 2));
            for offset in (BLOCK..PIECE).step_by(BLOCK) {
                assert_eq!(block_message(&mut source, 8).await?, (0, offset));
            }
            assert_eq!(server.app.library.engine.active_readers(), 0);

            let index = usize::from(seek);
            let start = index * PIECE;
            let play = range(start, 2 * BLOCK);
            let missing = if seek { 0 } else { BLOCK };
            for offset in (missing..PIECE).step_by(BLOCK) {
                assert_eq!(block_message(&mut source, 6).await?, (index, offset));
                send_block(&mut source, index, offset).await?;
            }
            let response = play.await??;
            assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
            assert_eq!(response.bytes().await?, data(start, 2 * BLOCK));
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        server.stop().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn adaptive_preload_alone_and_non_video_downloads_keep_verified_reads() -> Result<()> {
    for (name, smart_start) in [("Demo.mp4", false), ("Demo.bin", true)] {
        let seed = Seeder::from_files(vec![(name, data(0, 2 * PIECE))]).await?;
        seed.session.stop().await;
        let dir = tempfile::tempdir()?;
        let server = Server::start(dir.path(), &[]).await?;
        let settings = json!({"SmartStart": smart_start, "AdaptivePreload": true});
        server
            .post("/settings", json!({"action": "set", "sets": settings}))
            .await?
            .error_for_status()?;
        server.stop().await?;

        let peer = TcpListener::bind("127.0.0.1:0").await?;
        let server =
            Server::start(dir.path(), &["--peer", &peer.local_addr()?.to_string()]).await?;
        let saved = server.query("/settings", json!({"action": "get"})).await?;
        assert_eq!(saved["SmartStart"], smart_start);
        assert_eq!(saved["AdaptivePreload"], true);
        assert_eq!(saved["ResponsiveMode"], false);
        let item = server.upload(seed.torrent).await?;
        let hash = item["hash"].as_str().unwrap();
        let url = server.url(&format!("/stream/{name}?link={hash}&index=1&play"));
        let request = server.client.get(url).header(header::RANGE, "bytes=0-31");
        timeout(Duration::from_secs(5), async {
            let mut response = tokio::spawn(request.send());
            let mut source = request_first_piece(&peer, 56).await?;
            send_block(&mut source, 0, 0).await?;
            assert!(
                timeout(Duration::from_millis(1300), &mut response)
                    .await
                    .is_err()
            );
            for offset in (BLOCK..PIECE).step_by(BLOCK) {
                send_block(&mut source, 0, offset).await?;
            }
            let reply = response.await??;
            assert_eq!(reply.status(), StatusCode::PARTIAL_CONTENT);
            assert_eq!(reply.bytes().await?, data(0, 32));
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        server.stop().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_slot_handoff_keeps_partial_data_during_and_after_preload() -> Result<()> {
    let seed = Seeder::new(2 * PIECE).await?;
    seed.session.stop().await;
    for expired in [false, true] {
        let dir = tempfile::tempdir()?;
        let peer = TcpListener::bind("127.0.0.1:0").await?;
        let server =
            Server::start(dir.path(), &["--peer", &peer.local_addr()?.to_string()]).await?;
        let settings = json!({
            "CacheSize": PIECE,
            "PreloadCache": 100,
            "TorrentDisconnectTimeout": if expired { 1 } else { 6 },
        });
        server
            .post("/settings", json!({"action": "set", "sets": settings}))
            .await?
            .error_for_status()?;
        let item = server.upload(seed.torrent.clone()).await?;
        let hash = item["hash"].as_str().unwrap();
        let base = server.url(&format!("/stream/demo.mp4?link={hash}&index=1"));
        timeout(Duration::from_secs(5), async {
            server
                .client
                .get(format!("{base}&preload"))
                .send()
                .await?
                .error_for_status()?;
            let mut source = request_first_piece(&peer, 57).await?;
            send_block(&mut source, 0, 0).await?;
            let library = &server.app.library;
            let live = library.active(hash).unwrap().live().unwrap();
            while live
                .cache
                .snapshot()
                .1
                .get(&0)
                .is_none_or(|part| part.size == 0)
            {
                sleep(Duration::from_millis(10)).await;
            }
            if expired {
                while library.status(hash).unwrap().stat == 2 {
                    sleep(Duration::from_millis(10)).await;
                }
                let status = library.status(hash).unwrap();
                assert_eq!(status.stat, 3);
                assert_eq!(status.transfer.preload_size, 0);
                assert_eq!(status.transfer.preloaded_bytes, 0);
            } else {
                assert_eq!(library.status(hash).unwrap().stat, 2);
            }
            let cache = server
                .query("/cache", json!({"action": "get", "hash": hash}))
                .await?;
            assert_eq!(cache["Torrent"]["preloaded_bytes"], 0);
            let request = server
                .client
                .get(format!("{base}&play"))
                .header(header::RANGE, "bytes=0-31");
            let mut response = tokio::spawn(request.send());
            while library.engine.active_readers() == 0 {
                assert!(!response.is_finished());
                sleep(Duration::from_millis(10)).await;
            }
            tokio::select! {
                _ = sleep(Duration::from_millis(150)) => {}
                _ = &mut response => panic!("strict mode returned a partial piece"),
                _ = block_message(&mut source, 6) => panic!("preload data was requested again"),
            }
            // The peer will never resend the first block.
            for offset in (BLOCK..PIECE).step_by(BLOCK) {
                send_block(&mut source, 0, offset).await?;
            }
            let response = response.await??.error_for_status()?;
            assert_eq!(response.bytes().await?, data(0, 32));
            assert!(live.readers().is_empty());
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        server.stop().await?;
    }
    Ok(())
}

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
    let configure = |adaptive: bool, smart_start: bool, percent: u32| {
        server.post(
            "/settings",
            json!({
                "action": "set",
                "sets": {
                    "AdaptivePreload": adaptive,
                    "SmartStart": smart_start,
                    "PreloadCache": percent,
                }
            }),
        )
    };

    configure(true, false, 50).await?.error_for_status()?;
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
    configure(false, false, 50).await?.error_for_status()?;
    let fixed = warm_with(&server, hash, 1, "preload=external").await?;
    assert_eq!(fixed["preload_size"], length);
    configure(false, true, 50).await?.error_for_status()?;
    let smart = warm_with(&server, hash, 1, "preload=external").await?;
    assert_eq!(smart["preload_size"], 8 * MIB);
    configure(true, false, 10).await?.error_for_status()?;
    let small = warm_with(&server, hash, 1, "preload=external").await?;
    assert_eq!(small["preload_size"], 32 * MIB / 10);

    configure(true, true, 0).await?.error_for_status()?;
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
