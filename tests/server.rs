mod common;

use std::{net::Ipv4Addr, sync::Arc, time::Duration};

use anyhow::Result;
use axum::{Router, routing::get};
use common::Seeder;
use crabserver::{
    CrabServer, VERSION, config::Args, library::Library, links::Source, store::Store,
};
use reqwest::{Client, Url};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::Notify, time::timeout};
use tokio_util::task::AbortOnDropHandle;

#[tokio::test]
async fn new_magnet_can_repair_an_unresolved_saved_hash() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut args = Args::local(0, dir.path())?;
    args.allow_local_sources = true;
    let library = Library::open(args)?;
    let settings = json!({"DisableDHT": true, "RetrackersMode": 0});
    library.update_settings(Some(settings)).await?;
    let hash = "cd".repeat(20);
    let old = "udp://old.invalid:0/announce";
    let magnet = format!("magnet:?xt=urn:btih:{hash}&tr={old}");
    let source = Source::parse(&magnet, true)?;
    let failed = library.add(source, Default::default(), true).await?;
    assert!(
        timeout(Duration::from_secs(3), failed.metadata())
            .await?
            .is_err()
    );

    let tracker = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
    let fresh = format!("udp://{}/announce", tracker.local_addr()?);
    let source = Source::parse(&format!("magnet:?xt=urn:btih:{hash}&tr={fresh}"), true)?;
    library.add(source, Default::default(), true).await?;
    let mut packet = [0; 32];
    timeout(Duration::from_secs(3), tracker.recv_from(&mut packet)).await??;
    let record = library.record(&hash)?.unwrap();
    assert_eq!(record.trackers, [fresh.as_str(), old]);
    library.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn reopening_failed_magnet_uses_new_sources_once() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut args = Args::local(0, dir.path())?;
    args.allow_local_sources = true;
    let library = Library::open(args)?;
    let initial = json!({"DisableDHT": true, "RetrackersMode": 2});
    library.update_settings(Some(initial)).await?;
    let source = Source::parse(&"ab".repeat(20), false)?;
    let failed = library.add(source, Default::default(), true).await?;
    let error = timeout(Duration::from_secs(3), failed.metadata()).await?;
    assert!(error.is_err());
    let same = library.acquire(&failed.hash).await?;
    assert!(Arc::ptr_eq(&failed, &same));

    let tracker = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
    let settings = json!({
        "RetrackersMode": 1,
        "DefaultTrackers": format!("udp://{}/announce", tracker.local_addr()?)
    });
    library.update_settings(Some(settings)).await?;
    let retry = library.acquire(&failed.hash).await?;
    assert!(!Arc::ptr_eq(&retry, &failed));
    let mut request = [0; 32];
    let (len, _) = timeout(Duration::from_secs(3), tracker.recv_from(&mut request)).await??;
    assert_eq!(len, 16);
    assert!(Arc::ptr_eq(&retry, &library.acquire(&failed.hash).await?));
    library.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn embedded_first_magnet_uses_list_loaded_after_discovery_started() -> Result<()> {
    let seed = Seeder::new(1024 * 1024).await?;
    let hash = crabserver::metainfo::Metadata::parse(seed.torrent.clone())?.hash;
    let port = seed.addr.port();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let started = Arc::new(Notify::new());
    let release = started.clone();
    let routes = Router::new()
        .route(
            "/list",
            get(move || {
                let release = release.clone();
                async move {
                    // The first tracker must run before the list can finish.
                    release.notified().await;
                    format!("http://{address}/empty\nhttp://{address}/announce?token=a%2Bb")
                }
            }),
        )
        .route(
            "/empty",
            get(move || {
                started.notify_one();
                async { "d8:intervali120e5:peers0:e" }
            }),
        )
        .route(
            "/announce",
            get(move |uri: axum::http::Uri| async move {
                let query = uri.query().unwrap();
                assert!(query.contains("token=a%2Bb"));
                assert_eq!(
                    query.split('&').filter(|p| *p == "supportcrypto=1").count(),
                    1
                );
                let mut reply = b"d8:intervali120e5:peers6:".to_vec();
                reply.extend([127, 0, 0, 1]);
                reply.extend(port.to_be_bytes());
                reply.push(b'e');
                reply
            }),
        );
    let _tracker =
        AbortOnDropHandle::new(tokio::spawn(
            async move { axum::serve(listener, routes).await },
        ));
    let dir = tempfile::tempdir()?;
    let mut args = Args::local(0, dir.path())?;
    args.embedded = Some(Default::default());
    args.allow_local_sources = true;
    // Keep this test on loopback from startup, before the first settings POST.
    Store::open(dir.path(), false)?
        .save("settings", &json!({"UseTrackerMirrors": false}))
        .await?;
    let server = CrabServer::start(args).await?;
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()?;
    let base = Url::parse(server.url())?;
    let settings = base.join("settings")?;
    let torrents = base.join("torrents")?;
    let current = client
        .post(settings.clone())
        .json(&json!({"action": "get"}))
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    assert_eq!(current["UseTrackerMirrors"], false);
    assert_eq!(
        current["DefaultTrackers"].as_str().unwrap().lines().count(),
        15
    );
    client
        .post(settings)
        .json(&json!({
            "action": "set",
            "sets": {
                "DisableDHT": true,
                "DefaultTrackers": format!("http://{address}/empty"),
                "TrackersListURL": format!("http://{address}/list")
            }
        }))
        .send()
        .await?
        .error_for_status()?;

    // Match CrabPlay's add/get loop. No second add or server restart.
    let mut item = client
        .post(torrents.clone())
        .json(&json!({"action": "add", "link": format!("magnet:?xt=urn:btih:{hash}")}))
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    timeout(Duration::from_secs(5), async {
        loop {
            assert_eq!(item["hash"], hash);
            assert_ne!(item["stat"], 4, "{item}");
            if item["file_stats"][0]["id"] == 1 {
                assert_eq!(item["file_stats"][0]["length"], 1024 * 1024);
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            item = client
                .post(torrents.clone())
                .json(&json!({"action": "get", "hash": hash}))
                .send()
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
        }
    })
    .await??;
    server.stop().await?;
    seed.session.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn embedded_stream_continues_across_network_changes() -> Result<()> {
    let seed = Seeder::new(1024 * 1024).await?;
    let hash = crabserver::metainfo::Metadata::parse(seed.torrent.clone())?.hash;
    let dir = tempfile::tempdir()?;
    let mut args = Args::local(0, dir.path())?;
    args.embedded = Some(Default::default());
    args.offline = true;
    args.peer.push(seed.addr);
    let server = CrabServer::start(args).await?;
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .build()?;
    let base = Url::parse(server.url())?;
    let path = format!("stream/Demo.mp4?link={hash}&index=1&play");
    let mut local = client
        .get(base.join(&path)?)
        .header("Range", "bytes=0-786431")
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(local.status(), reqwest::StatusCode::PARTIAL_CONTENT);
    let mut bytes = local.chunk().await?.unwrap().to_vec();
    for ip in [
        Ipv4Addr::UNSPECIFIED,
        Ipv4Addr::LOCALHOST,
        Ipv4Addr::new(192, 0, 2, 1),
    ] {
        assert!(server.set_lan_address(Some(ip)).await.is_err());
    }

    // Only open a real network interface when the test host supplies one.
    if let Ok(address) = std::env::var("CRAB_TEST_LAN_IPV4") {
        let ip = address.parse::<Ipv4Addr>()?;
        server.set_lan_address(Some(ip)).await?;
        let mut network = base.clone();
        network.set_ip_host(ip.into()).unwrap();
        let remote = client
            .get(network.join(&path)?)
            .header("Origin", "https://lampa.mx")
            .header("Range", "bytes=4096-135167")
            .send()
            .await?;
        assert_eq!(remote.status(), reqwest::StatusCode::PARTIAL_CONTENT);
        assert!(remote.bytes().await? == common::data(4096, 131072));
        server.set_lan_address(None).await?;
        assert!(
            tokio::net::TcpStream::connect((ip, base.port().unwrap()))
                .await
                .is_err()
        );
    }
    server.set_lan_address(None).await?;
    while let Some(chunk) = local.chunk().await? {
        bytes.extend_from_slice(&chunk);
    }
    assert_eq!(bytes.len(), 786432);
    assert!(bytes == common::data(0, bytes.len()));
    server.stop().await?;
    seed.session.stop().await;
    Ok(())
}

#[tokio::test]
async fn embedded_instance_releases_database_and_port_on_every_stop() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut args = Args::local(0, dir.path())?;
    args.offline = true;
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()?;
    for round in 0..4 {
        let mut server = CrabServer::start(args.clone()).await?;
        assert!(server.is_running());
        let url = Url::parse(server.url())?;
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        let port = url.port().unwrap();
        if args.port != 0 {
            assert_eq!(port, args.port);
        }
        args.port = port;
        let version = client
            .get(url.join("echo")?)
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;
        assert_eq!(version, VERSION);

        // A caller can race wait() against other events without losing
        // ownership of the task that drains all listeners on shutdown.
        assert!(
            timeout(Duration::from_millis(10), server.wait())
                .await
                .is_err()
        );
        if round % 2 == 0 {
            server.stop().await?;
        } else {
            client
                .post(url.join("shutdown")?)
                .json(&json!({"confirm": true}))
                .send()
                .await?
                .error_for_status()?;
            timeout(Duration::from_secs(6), server.wait()).await??;
            assert!(!server.is_running());
        }
    }
    Ok(())
}

#[tokio::test]
async fn failed_bind_releases_storage_and_dropping_handle_closes_listener() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let occupied = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let addr = occupied.local_addr()?;
    let mut args = Args::local(addr.port(), dir.path())?;
    args.offline = true;
    assert!(CrabServer::start(args.clone()).await.is_err());
    drop(occupied);

    let server = CrabServer::start(args).await?;
    drop(server);
    timeout(Duration::from_secs(5), async {
        while TcpListener::bind(addr).await.is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn mobile_restart_waits_only_for_a_transient_database_lock() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut args = Args::local(0, dir.path())?;
    args.offline = true;
    args.embedded = Some(crabserver::config::Embedded::default());

    // A previous host may still be closing its file after TSStop returned.
    let path = dir.path().join("crabserver.redb");
    let previous = redb::Database::create(&path)?;
    let release = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(previous);
    });
    let server = CrabServer::start(args.clone()).await?;
    release.await?;
    server.stop().await?;

    // A different owner must not be displaced by the embedded server.
    let owner = redb::Database::open(&path)?;
    let result = timeout(Duration::from_secs(2), CrabServer::start(args.clone())).await?;
    let error = result.err().expect("concurrent database owner");
    assert!(matches!(
        error.downcast_ref::<redb::DatabaseError>(),
        Some(redb::DatabaseError::DatabaseAlreadyOpen)
    ));
    drop(owner);
    CrabServer::start(args).await?.stop().await
}
