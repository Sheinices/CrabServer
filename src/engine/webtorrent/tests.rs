use super::*;
use crate::{
    config::MIB,
    engine::Engine,
    metainfo::{Labels, Metadata, Record},
};
use clap::Parser;
use futures_util::{SinkExt, StreamExt};
use librqbit::{
    AddTorrent, AddTorrentOptions, CreateTorrentOptions, Session, SessionOptions, create_torrent,
    spawn_utils::BlockingSpawner,
};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{ClientConfig, RootCertStore, ServerConfig, pki_types::PrivatePkcs8KeyDer},
    server::TlsStream,
};
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

#[test]
fn webtorrent_requires_an_explicit_allowed_transport() {
    let mut args = Args::parse_from(["test"]);
    let mut settings = Settings::default();
    assert!(!enabled(&args, &settings));
    settings.enable_webtorrent = true;
    assert!(enabled(&args, &settings));
    settings.force_encrypt = true;
    assert!(!enabled(&args, &settings));
    settings.force_encrypt = false;
    args.offline = true;
    assert!(!enabled(&args, &settings));
    args.offline = false;
    args.proxyurl = Some("socks5://127.0.0.1:8080".into());
    assert!(!enabled(&args, &settings));
    for invalid in [
        "http://localhost:80",
        "user:pass@host:80",
        "a:0",
        "b:65536",
        "bad",
    ] {
        assert!(settings.update(json!({"WebTorrentSTUN": invalid})).is_err());
    }
}

#[tokio::test]
async fn trackers_exclude_webtorrent_when_private_or_disabled() {
    let engine = Engine::new(Arc::new(Args::parse_from(["test"])));
    let mut settings = Settings {
        retrackers_mode: 0,
        ..Default::default()
    };
    let trackers = [
        "ws://example.org/".to_owned(),
        "wss://user:pass@example.org/".to_owned(),
        "wss://example.org/".to_owned(),
        "wss://127.0.0.1:8080/".to_owned(),
    ];
    assert!(engine.trackers(&trackers, false, &settings).is_empty());
    settings.enable_webtorrent = true;
    assert_eq!(
        engine.trackers(&trackers, false, &settings),
        [trackers[2].clone()]
    );
    assert!(engine.trackers(&trackers, true, &settings).is_empty());
}

type TestSocket = WebSocketStream<TlsStream<TcpStream>>;

async fn client(listener: &TcpListener, tls: &TlsAcceptor) -> Result<(TestSocket, Value)> {
    let (stream, _) = listener.accept().await?;
    let mut ws = accept_async(tls.accept(stream).await?).await?;
    let message = ws.next().await.context("expected announce")??;
    let announce: Value = serde_json::from_str(message.to_text()?)?;
    ensure!(announce["action"] == "announce");
    ensure!(announce["event"] == "started");
    ensure!(announce["offers"][0]["offer"]["type"] == "offer");
    Ok((ws, announce))
}

// Relay only WebTorrent signalling. Neither endpoint has a listening peer
// socket, a DHT or a TCP tracker that could accidentally carry the test file.
async fn relay(listener: TcpListener, tls: TlsAcceptor) -> Result<()> {
    let (mut first, a) = client(&listener, &tls).await?;
    let (mut second, b) = client(&listener, &tls).await?;
    ensure!(a["info_hash"] == b["info_hash"]);
    ensure!(a["peer_id"] != b["peer_id"]);
    let offer = json!({
        "action": "announce",
        "info_hash": a["info_hash"],
        "peer_id": a["peer_id"],
        "offer_id": a["offers"][0]["offer_id"],
        "offer": a["offers"][0]["offer"],
    });
    second.send(Message::Text(offer.to_string().into())).await?;
    let message = second.next().await.context("missing answer")??;
    let answer: Value = serde_json::from_str(message.to_text()?)?;
    ensure!(answer["to_peer_id"] == a["peer_id"]);
    ensure!(answer["offer_id"] == offer["offer_id"]);
    ensure!(answer["answer"]["type"] == "answer");
    first.send(message).await?;
    // The tracker can go away once the two peers have exchanged descriptions.
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn secure_tracker_and_data_channel_deliver_verified_pieces_without_tcp_peers() -> Result<()> {
    let tracker = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("wss://{}/announce", tracker.local_addr()?);
    let pair = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
    let mut roots = RootCertStore::empty();
    roots.add(pair.cert.der().clone())?;
    let provider = Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider());
    let tls = ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(
            vec![pair.cert.der().clone()],
            PrivatePkcs8KeyDer::from(pair.signing_key.serialize_der()).into(),
        )?;
    let relay = AbortOnDropHandle::new(tokio::spawn(relay(
        tracker,
        TlsAcceptor::from(Arc::new(tls)),
    )));
    let client = Arc::new(
        ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );
    let transport = || {
        Arc::new(Transport::new(
            Options {
                allow_local: true,
                ipv6: false,
                stun: String::new(),
                tls: Some(client.clone()),
            },
            4,
        ))
    };
    let options = |adapter: Arc<Transport>| SessionOptions {
        dht: None,
        disable_local_service_discovery: true,
        webtorrent: Some(adapter),
        ..Default::default()
    };

    let seed_dir = tempfile::tempdir()?;
    let file = seed_dir.path().join("test.mp4");
    let bytes: Vec<u8> = (0..256 * 1024 + 531).map(|p| (p % 251) as u8).collect();
    tokio::fs::write(&file, &bytes).await?;
    let meta = Metadata::parse(
        create_torrent(
            &file,
            CreateTorrentOptions {
                piece_length: Some(64 * 1024),
                ..Default::default()
            },
            &BlockingSpawner::new(1),
        )
        .await?
        .as_bytes()?,
    )?;
    let record = Record {
        hash: meta.hash.clone(),
        name: meta.name.clone(),
        timestamp: 0,
        torrent_size: meta.total,
        labels: Labels::default(),
        media_kind: None,
        trackers: vec![url],
        peers: vec![],
        private: false,
    };
    let seed = Session::new_with_opts(seed_dir.path().to_owned(), options(transport())).await?;
    let handle = seed
        .add_torrent(
            AddTorrent::from_bytes(meta.for_engine(&record.trackers)),
            Some(AddTorrentOptions {
                overwrite: true,
                output_folder: Some(seed_dir.path().display().to_string()),
                ..Default::default()
            }),
        )
        .await?
        .into_handle()
        .unwrap();
    handle.wait_until_initialized().await?;
    assert_eq!(handle.stats().progress_bytes, bytes.len() as u64);
    assert!(seed.listen_addr().is_none());

    let dir = tempfile::tempdir()?;
    let args = Args::parse_from([
        "test",
        "--allow-local-sources",
        "--path",
        dir.path().to_str().unwrap(),
    ]);
    let settings = Settings {
        retrackers_mode: 0,
        enable_webtorrent: true,
        disable_dht: true,
        cache_size: MIB,
        torrent_disconnect_timeout: 12,
        ..Default::default()
    };
    let engine = Engine::new(Arc::new(args));
    let downloader = transport();
    let session =
        Session::new_with_opts(dir.path().to_owned(), options(downloader.clone())).await?;
    assert!(session.listen_addr().is_none());
    *engine.session.lock().await = Some(session);
    let live = engine
        .start(&meta, &record, &settings, CancellationToken::new())
        .await?;
    let mut reader = live
        .reader(meta.file(1).unwrap(), 0, bytes.len() as u64)
        .await?;
    timeout(Duration::from_secs(8), relay)
        .await
        .context("WSS handshake")???;
    let mut received = vec![0u8; bytes.len()];
    timeout(Duration::from_secs(14), async {
        let mut offset = 0;
        while offset < received.len() {
            let count = reader.read(&mut received[offset..]).await?;
            ensure!(count > 0, "unexpected end of channel");
            offset += count;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("WebRTC piece transfer")??;
    assert!(received == bytes);
    assert!(downloader.waiting.lock().is_empty());
    drop(reader);
    live.close().await;
    engine.stop().await;
    seed.stop().await;
    assert_eq!(engine.reserved_bytes(), 0);
    Ok(())
}
