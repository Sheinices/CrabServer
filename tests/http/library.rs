use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn temporary_magnet_updates_its_category_when_episode_files_arrive() -> Result<()> {
    use crabserver::metainfo::Metadata;

    let seed = Seeder::from_files(vec![
        ("S01E01.mkv", data(0, 4096)),
        ("S01E02.mkv", data(1, 4096)),
    ])
    .await?;
    let hash = Metadata::parse(seed.torrent.clone())?.hash;
    let dir = tempfile::tempdir()?;
    let server = Server::start(dir.path(), &["--peer", &seed.addr.to_string()]).await?;
    let added = server
        .query(
            "/torrents",
            json!({
                "action": "add",
                "link": format!("magnet:?xt=urn:btih:{hash}&dn=Demo.1080p"),
                "category": null,
                "save_to_db": false
            }),
        )
        .await?;
    assert_eq!(added["saved"], false);
    let active = server.app.library.active(&hash).unwrap();
    tokio::time::timeout(Duration::from_secs(8), active.metadata()).await??;
    assert!(active.live().is_none());
    drop(active);

    let item = server
        .query("/torrents", json!({"action": "get", "hash": hash}))
        .await?;
    assert_eq!(item["category"], "tv");
    assert_eq!(item["category_auto"], true);
    let summary = server
        .query("/torrents", json!({"action": "summary"}))
        .await?;
    assert_eq!(summary[0]["category"], "tv");
    assert!(summary[0].get("file_stats").is_none());
    for category in ["tv", "movie", "uncategorized"] {
        let playlist = server
            .client
            .get(server.url(&format!("/playlistall/all.m3u?category={category}")))
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;
        assert_eq!(playlist.contains(&hash), category == "tv");
    }
    assert!(server.app.library.store.records()?.is_empty());
    server.stop().await?;
    seed.session.stop().await;
    Ok(())
}

#[tokio::test]
async fn saved_categories_survive_edits_and_upgrade_without_activation() -> Result<()> {
    use crabserver::{
        metainfo::{Metadata, Record, torrent_envelope},
        store::Store,
    };

    let dir = tempfile::tempdir()?;
    let info = b"d5:filesld6:lengthi5e4:pathl7:01.flaceee4:name5:Album12:piece lengthi16384e6:pieces20:12345678901234567890e";
    let meta = Metadata::parse(torrent_envelope(info, &[]))?;
    let hash = meta.hash;
    let mut old = Record::new(hash.clone());
    old.name = meta.name;
    old.torrent_size = meta.total;
    old.labels.title = "Альбом".into();
    old.labels.data = "original data".into();
    let store = Store::open(dir.path(), false)?;
    store.put(&old, Some(meta.bytes)).await?;
    drop(store);

    for read_only in [true, false] {
        let args: &[&str] = if read_only { &["--rdb"] } else { &[] };
        let server = Server::start(dir.path(), args).await?;
        for action in ["list", "summary"] {
            let items = server.query("/torrents", json!({"action": action})).await?;
            assert_eq!(items[0]["category"], "music");
            assert_eq!(items[0]["category_auto"], true);
            assert_eq!(items[0]["stat"], 5);
            if action == "list" {
                assert_eq!(items[0]["data"], old.labels.data);
            }
        }
        assert!(server.app.library.active(&hash).is_none());
        let stored = &server.app.library.store.records()?[0];
        assert_eq!(stored.media_kind.is_none(), read_only);
        assert_eq!(stored.labels, old.labels);
        server.stop().await?;
    }

    for (category, expected) in [("custom", "custom"), ("uncategorized", ""), ("", "music")] {
        let server = Server::start(dir.path(), &[]).await?;
        server
            .post(
                "/torrents",
                json!({"action": "set", "hash": hash, "category": category}),
            )
            .await?
            .error_for_status()?;
        server
            .post(
                "/torrents",
                json!({"action": "set", "hash": hash, "title": "Новое имя"}),
            )
            .await?
            .error_for_status()?;
        assert!(server.app.library.active(&hash).is_none());
        server.stop().await?;

        let server = Server::start(dir.path(), &[]).await?;
        let list = server.query("/torrents", json!({"action": "list"})).await?;
        assert_eq!(list[0]["title"], "Новое имя");
        assert_eq!(list[0]["category"], expected);
        assert_eq!(list[0]["category_auto"], category.is_empty());
        assert_eq!(list[0]["data"], old.labels.data);
        let item = server
            .query("/torrents", json!({"action": "get", "hash": hash}))
            .await?;
        assert_eq!(item["category"], expected);
        server.stop().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scanning_more_than_64_saved_torrents_keeps_playback_and_reopens_idle_entries() -> Result<()>
{
    use crabserver::metainfo::{Metadata, torrent_envelope};

    let dir = tempfile::tempdir()?;
    let seed = Seeder::new(MIB as usize).await?;
    let server = Server::start(dir.path(), &["--peer", &seed.addr.to_string()]).await?;
    let library = &server.app.library;
    let playing = server.upload(seed.torrent.clone()).await?;
    let mut reader = {
        let active = library.active(playing["hash"].as_str().unwrap()).unwrap();
        let meta = active.metadata().await?;
        let live = library.start(&active).await?;
        live.reader(meta.file(1).unwrap(), 0, MIB).await?
    };
    // Only the reader holds the live stream while the library is scanned.
    let mut bytes = [0; 128];
    let first = reader.read(&mut bytes).await?;
    assert_eq!(bytes[..first], data(0, first));
    let mut hashes = Vec::new();
    for index in 100..170 {
        let info = format!(
            "d6:lengthi5e4:name7:{index}.mp412:piece lengthi16384e6:pieces20:12345678901234567890e"
        );
        let meta = Metadata::parse(torrent_envelope(info.as_bytes(), &[]))?;
        hashes.push(meta.hash.clone());
        library.import_file(meta).await?;
    }

    for hash in &hashes {
        let url = server.url(&format!("/stream/x?link={hash}&index=1&stat"));
        let response = server.client.get(url).send().await?.error_for_status()?;
        let status = response.json::<Value>().await?;
        assert_eq!(status["hash"], *hash);
        assert_eq!(status["file_stats"][0]["length"], 5);
    }
    let items = library.list();
    assert_eq!(items.len(), 71);
    assert!(items.iter().all(|item| item.saved));
    assert_eq!(items.iter().filter(|item| item.in_database()).count(), 7);
    assert!(library.active(&hashes[0]).is_none());
    let held: Vec<_> = items
        .iter()
        .filter_map(|item| library.active(&item.hash))
        .collect();
    assert_eq!(held.len(), 64);
    let url = server.url(&format!("/stream/x?link={}&index=1&stat", hashes[0]));
    let busy = server.client.get(&url).send().await?;
    assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
    let report = server
        .client
        .get(server.url("/waf/activity?limit=1"))
        .send()
        .await?;
    let report = report.error_for_status()?.json::<Value>().await?;
    assert_eq!(report["events"][0]["reason"], "active_torrent_limit");
    let missing = server
        .client
        .get(server.url(&format!("/play/{}/1", "0".repeat(40))))
        .send()
        .await?;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    drop(held);
    server.client.get(url).send().await?.error_for_status()?;
    let reopened = library.acquire(&hashes[0]).await?;
    assert_eq!(reopened.metadata().await?.name, "100.mp4");
    drop(reopened);
    let next = reader.read(&mut bytes).await?;
    assert_eq!(bytes[..next], data(first, next));
    drop(reader);
    server.stop().await?;
    seed.session.stop().await;
    Ok(())
}

#[tokio::test]
async fn large_saved_library_streams_labels_without_activating_entries() -> Result<()> {
    use crabserver::metainfo::{Labels, Metadata, torrent_envelope};

    let dir = tempfile::tempdir()?;
    let server = Server::start(dir.path(), &[]).await?;
    let library = &server.app.library;
    let data = "любимая серия".repeat(300);
    let tracker = "https://example.test/announce";
    let mut hash = String::new();
    for index in 100..180 {
        let info = format!(
            "d6:lengthi5e4:name7:{index}.mp412:piece lengthi16384e6:pieces20:12345678901234567890e"
        );
        let meta = Metadata::parse(torrent_envelope(info.as_bytes(), &[tracker.into()]))?;
        hash = meta.hash.clone();
        let title = meta.name.clone();
        library.import_file(meta).await?;
        library
            .set(
                &hash,
                Labels {
                    title,
                    data: data.clone(),
                    ..Default::default()
                },
            )
            .await?;
    }
    assert!(
        library
            .list()
            .iter()
            .all(|item| item.in_database() && item.labels.data.is_empty())
    );
    server.stop().await?;

    let server = Server::start(dir.path(), &[]).await?;
    let list = server.query("/torrents", json!({"action": "list"})).await?;
    let summary = server
        .query("/torrents", json!({"action": "summary"}))
        .await?;
    assert_eq!(list.as_array().unwrap().len(), 80);
    for (item, light) in list
        .as_array()
        .unwrap()
        .iter()
        .zip(summary.as_array().unwrap())
    {
        assert_eq!(item["hash"], light["hash"]);
        assert_eq!(item["stat"], 5);
        assert_eq!(item["data"], data);
        assert!(light.get("data").is_none());
    }
    server
        .post(
            "/torrents",
            json!({
                "action": "set",
                "hash": hash,
                "title": "Семейный архив"
            }),
        )
        .await?
        .error_for_status()?;
    let magnet = server
        .query("/torrents", json!({"action": "magnet", "hash": hash}))
        .await?;
    assert!(magnet["magnet"].as_str().unwrap().contains("example.test"));
    let record = server
        .query("/torrents", json!({"action": "get", "hash": hash}))
        .await?;
    assert_eq!(record["title"], "Семейный архив");
    assert_eq!(record["data"], data);
    assert_eq!(record["file_stats"][0]["id"], 1);
    server.stop().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drop_active_power_toggle_and_web_assets() -> Result<()> {
    use crabserver::metainfo::torrent_envelope;

    let dir = tempfile::tempdir()?;
    let server = Server::start(dir.path(), &["--prisma", "--ip", "127.0.0.1"]).await?;

    for (path, expected_type) in [
        ("/", "text/html"),
        ("/app.css", "text/css"),
        ("/settings.css", "text/css"),
        ("/waf.css", "text/css"),
        ("/app.js", "text/javascript"),
        ("/stats.css", "text/css"),
        ("/stats.js", "text/javascript"),
        ("/player.js", "text/javascript"),
        ("/cast.html", "text/html"),
        ("/cast.js", "text/javascript"),
        ("/hls.min.js", "text/javascript"),
        ("/hls.LICENSE", "text/plain"),
        ("/settings.js", "text/javascript"),
        ("/waf.js", "text/javascript"),
        ("/logo.png", "image/png"),
        ("/favicon.png", "image/png"),
        ("/favicon.ico", "image/png"),
    ] {
        let resp = server.client.get(server.url(path)).send().await?;
        assert_eq!(resp.status(), StatusCode::OK, "asset {path}");
        assert!(
            resp.headers()[header::CONTENT_TYPE]
                .to_str()?
                .starts_with(expected_type),
            "content type for {path}"
        );
        assert!(!resp.bytes().await?.is_empty(), "body for {path}");
    }

    let saved_bytes = torrent_envelope(
        b"d6:lengthi10e4:name9:saved.mp412:piece lengthi16384e6:pieces20:12345678901234567890e",
        &[],
    );
    let temp_bytes = torrent_envelope(
        b"d6:lengthi10e4:name8:temp.mp412:piece lengthi16384e6:pieces20:09876543210987654321e",
        &[],
    );

    let saved = server.upload(saved_bytes).await?;
    let saved_hash = saved["hash"].as_str().unwrap().to_owned();
    assert_eq!(saved["stat"], 3);

    let temp_form = reqwest::multipart::Form::new()
        .text("save", "false")
        .part("file", reqwest::multipart::Part::bytes(temp_bytes.to_vec()));
    let temp = server
        .client
        .post(server.url("/torrent/upload"))
        .multipart(temp_form)
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    let temp_hash = temp["hash"].as_str().unwrap().to_owned();
    assert_eq!(temp["stat"], 3);
    assert_eq!(temp["saved"], false);

    // Drop all active torrents: keeps saved in DB (stat 5), removes temporary.
    server
        .post("/torrents", json!({"action": "drop_active"}))
        .await?
        .error_for_status()?;
    let summary = server
        .query("/torrents", json!({"action": "summary"}))
        .await?;
    let rows = summary.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["hash"], saved_hash);
    assert_eq!(rows[0]["stat"], 5);
    assert!(!server.app.library.contains(&temp_hash));

    // Re-activate saved torrent, then verify cross-origin /power is forbidden.
    let active = server
        .query("/torrents", json!({"action": "get", "hash": saved_hash}))
        .await?;
    assert_eq!(active["stat"], 3);

    let forbidden = server
        .client
        .post(server.url("/power"))
        .header("Origin", "http://prisma.ws")
        .json(&json!({"enabled": false}))
        .send()
        .await?;
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

    // Pause server via admin /power endpoint.
    let paused = server.query("/power", json!({"enabled": false})).await?;
    assert_eq!(paused["enabled"], false);
    let version = server
        .client
        .get(server.url("/version"))
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert_eq!(version["enabled"], false);
    assert_eq!(
        server
            .client
            .get(server.url("/echo"))
            .send()
            .await?
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        server
            .client
            .get(server.url(&format!("/play/{saved_hash}/1")))
            .send()
            .await?
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        server
            .post("/torrents", json!({"action": "get", "hash": saved_hash}))
            .await?
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let summary_while_off = server
        .query("/torrents", json!({"action": "summary"}))
        .await?;
    assert_eq!(summary_while_off[0]["stat"], 5);

    // Resume server and verify normal operation returns.
    let resumed = server.query("/power", json!({"enabled": true})).await?;
    assert_eq!(resumed["enabled"], true);
    assert_eq!(
        server
            .client
            .get(server.url("/echo"))
            .send()
            .await?
            .status(),
        StatusCode::OK
    );
    let reopened = server
        .query("/torrents", json!({"action": "get", "hash": saved_hash}))
        .await?;
    assert_eq!(reopened["stat"], 3);

    server.stop().await?;
    Ok(())
}
