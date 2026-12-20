use std::{sync::Arc, time::Duration};

use anyhow::Result;
use clap::Parser;
use crabserver::{
    config::{Args, Settings},
    engine::{Engine, Live},
    library::Library,
    links::Source,
    metainfo::{Metadata, Record},
};
use tokio::{
    io::copy_bidirectional,
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use super::common::{Seeder, data};

fn local_engine(dir: &tempfile::TempDir) -> Engine {
    let args = Args::parse_from([
        "test",
        "--path",
        dir.path().to_str().unwrap(),
        "--torrentaddr",
        "127.0.0.1:0",
        "--allow-local-sources",
    ]);
    Engine::new(Arc::new(args))
}

fn local_settings() -> Settings {
    Settings {
        connections_limit: 2,
        disable_dht: true,
        disable_pex: true,
        disable_utp: true,
        disable_upnp: true,
        retrackers_mode: 2,
        ..Default::default()
    }
}

async fn read_first_piece(engine: &Engine, meta: &Metadata, record: &Record) -> Result<()> {
    let live = engine
        .start(meta, record, &local_settings(), CancellationToken::new())
        .await?;
    verify_first_piece(&live, meta).await?;
    live.close().await;
    assert_eq!(engine.reserved_bytes(), 0);
    Ok(())
}

async fn verify_first_piece(live: &Arc<Live>, meta: &Metadata) -> Result<()> {
    let mut buf = vec![0; meta.piece_length as usize];
    let mut reader = live
        .reader(meta.file(1).unwrap(), 0, meta.piece_length)
        .await?;
    let mut read = 0;
    while read < buf.len() {
        let count = reader.read(&mut buf[read..]).await?;
        assert!(count > 0);
        read += count;
    }
    assert_eq!(buf, data(0, buf.len()));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn cold_magnet_keeps_the_metadata_source_ahead_of_unresponsive_candidates() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let args = Args::parse_from(["test", "--offline", "--path", dir.path().to_str().unwrap()]);
    let engine = Engine::new(Arc::new(args));
    let seed = Seeder::new(256 * 1024).await?;
    let first = TcpListener::bind("127.0.0.1:0").await?;
    let second = TcpListener::bind("127.0.0.1:0").await?;
    let mut record = Record::new(Metadata::parse(seed.torrent.clone())?.hash);
    record.peers = vec![first.local_addr()?, second.local_addr()?, seed.addr];

    // Resolving a magnet can use more concurrent handshakes than playback.
    // The only responsive peer would otherwise miss both playback slots.
    let meta = timeout(
        Duration::from_secs(5),
        engine.resolve(&record, &local_settings()),
    )
    .await??;
    timeout(
        Duration::from_secs(5),
        read_first_piece(&engine, &meta, &record),
    )
    .await??;
    assert_eq!(meta.peers.first(), Some(&seed.addr));
    assert_eq!(
        meta.peers.iter().filter(|&&addr| addr == seed.addr).count(),
        1
    );
    engine.stop().await;
    seed.session.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn reopen_uses_verified_source_before_a_full_queue_of_silent_peers() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let engine = local_engine(&dir);
    let seed = Seeder::new(256 * 1024).await?;
    let meta = Metadata::parse(seed.torrent.clone())?;
    let mut record = Record::new(meta.hash.clone());
    record.peers.push(seed.addr);
    timeout(
        Duration::from_secs(5),
        read_first_piece(&engine, &meta, &record),
    )
    .await??;

    // Both endpoints accept TCP but never return a BitTorrent handshake.
    // The useful source now exists only in the engine's short-lived history.
    let first = TcpListener::bind("127.0.0.1:0").await?;
    let second = TcpListener::bind("127.0.0.1:0").await?;
    record.peers = vec![first.local_addr()?, second.local_addr()?];
    timeout(
        Duration::from_secs(5),
        read_first_piece(&engine, &meta, &record),
    )
    .await??;
    assert_eq!(record.peers, [first.local_addr()?, second.local_addr()?]);

    record.peers.clear();
    let resolved = timeout(
        Duration::from_secs(5),
        engine.resolve(&record, &local_settings()),
    )
    .await??;
    assert_eq!(resolved.hash, meta.hash);
    engine.stop().await;
    seed.session.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_stale_favorite_leaves_room_for_a_new_source() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let engine = local_engine(&dir);
    let seed = Seeder::new(256 * 1024).await?;
    let meta = Metadata::parse(seed.torrent.clone())?;
    let mut record = Record::new(meta.hash.clone());

    // The proxy serves only the first connection. On the second opening
    // it accepts TCP but never answers the handshake.
    let proxy = TcpListener::bind("127.0.0.1:0").await?;
    record.peers = vec![proxy.local_addr()?];
    let forward = async {
        let (mut client, _) = proxy.accept().await?;
        let mut server = TcpStream::connect(seed.addr).await?;
        copy_bidirectional(&mut client, &mut server).await?;
        Ok::<_, anyhow::Error>(())
    };
    timeout(Duration::from_secs(5), async {
        tokio::try_join!(forward, read_first_piece(&engine, &meta, &record))
    })
    .await??;

    record.peers = vec![seed.addr];
    timeout(Duration::from_secs(5), async {
        tokio::try_join!(
            async { Ok::<_, anyhow::Error>(proxy.accept().await?) },
            read_first_piece(&engine, &meta, &record)
        )
    })
    .await??;
    engine.stop().await;
    seed.session.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn dropping_a_saved_torrent_keeps_hints_only_in_memory_until_deletion() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut args = Args::local(0, dir.path())?;
    args.torrentaddr = Some(([127, 0, 0, 1], 0).into());
    args.allow_local_sources = true;
    let library = Library::open(args)?;
    let settings = local_settings();
    library
        .update_settings(Some(serde_json::to_value(&settings)?))
        .await?;

    let seed = Seeder::new(256 * 1024).await?;
    let mut source = Source::from_bytes(seed.torrent.clone())?;
    let hash = source.hash.clone();
    // Simulate a peer learned during magnet resolution, not an explicit x.pe.
    source.metadata.as_mut().unwrap().peers.push(seed.addr);
    let first = library.add(source, Default::default(), true).await?;
    let meta = first.metadata().await?;
    let live = library.start(&first).await?;
    timeout(Duration::from_secs(5), verify_first_piece(&live, &meta)).await??;
    drop(live);
    library.remove(Some(&hash), true).await?;

    let record = library.record(&hash)?.unwrap();
    assert!(record.peers.is_empty());
    let second = library.acquire(&hash).await?;
    let meta = second.metadata().await?;
    assert!(meta.peers.is_empty());
    let live = library.start(&second).await?;
    timeout(Duration::from_secs(5), verify_first_piece(&live, &meta)).await??;
    drop(live);
    library.remove(Some(&hash), false).await?;

    // With no trackers, DHT or explicit peers only a leaked hint could
    // resolve this magnet again.
    let resolved = timeout(
        Duration::from_secs(5),
        library.engine.resolve(&record, &settings),
    )
    .await?;
    assert!(resolved.is_err());
    library.shutdown().await;
    seed.session.stop().await;
    Ok(())
}
