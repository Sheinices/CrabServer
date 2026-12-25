mod common;
#[path = "engine/handshakes.rs"]
mod handshakes;
#[path = "engine/magnet_pex.rs"]
mod magnet_pex;
#[path = "engine/preferred_peers.rs"]
mod preferred_peers;
#[path = "engine/slow_peer.rs"]
mod slow_peer;

use anyhow::Result;
use clap::Parser;
use crabserver::{
    config::{Args, MIB, Settings},
    engine::{Engine, Live},
    metainfo::{Labels, Metadata, Record},
};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use common::{Seeder, data};

async fn read_first_piece(
    engine: &Engine,
    meta: &Metadata,
    record: &Record,
    settings: &Settings,
) -> Result<()> {
    let live = engine
        .start(meta, record, settings, CancellationToken::new())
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

#[tokio::test]
async fn download_limit_accepts_one_full_block_even_below_16_kib_per_second() -> Result<()> {
    use librqbit::limits::{Limits, LimitsConfig};
    use std::{num::NonZeroU32, time::Duration};
    use tokio::time::timeout;

    let block = NonZeroU32::new(16 * 1024).unwrap();
    let limits = Limits::new(LimitsConfig {
        download_bps: NonZeroU32::new(8 * 1024),
        ..Default::default()
    });
    timeout(Duration::from_secs(1), limits.prepare_for_download(block)).await??;
    assert!(
        timeout(
            Duration::from_millis(100),
            limits.prepare_for_download(block)
        )
        .await
        .is_err()
    );
    limits.set_download_bps(NonZeroU32::new(u32::MAX - 1023));
    timeout(Duration::from_secs(1), limits.prepare_for_download(block)).await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn peer_exchange_respects_settings_and_offline_mode() -> Result<()> {
    use std::time::Duration;

    let seed = Seeder::new(4 * 65536).await?;
    let meta = Metadata::parse(seed.torrent.clone())?;
    seed.session.stop().await;
    for (offline, disabled, advertised) in [
        (false, false, true),
        (false, true, false),
        (true, false, false),
    ] {
        let dir = tempfile::tempdir()?;
        let peer = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let mut args = Args::parse_from([
            "test",
            "--torrentaddr",
            "127.0.0.1:0",
            "--path",
            dir.path().to_str().unwrap(),
            "--peer",
            &peer.local_addr()?.to_string(),
        ]);
        args.offline = offline;
        let settings = Settings {
            disable_dht: true,
            disable_utp: true,
            disable_pex: disabled,
            retrackers_mode: 2,
            ..Default::default()
        };
        let engine = Engine::new(Arc::new(args));
        let record = Record::new(meta.hash.clone());
        let live = engine
            .start(&meta, &record, &settings, CancellationToken::new())
            .await?;
        let reader = live.reader(meta.file(1).unwrap(), 0, 4096).await?;
        let (_, extension) =
            tokio::time::timeout(Duration::from_secs(5), magnet_pex::handshake(&peer)).await??;
        assert_eq!(extension != 0, advertised);
        drop(reader);
        live.close().await;
        engine.stop().await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_a_partial_piece_wakes_a_seek_with_one_cache_slot() -> Result<()> {
    use std::{num::NonZeroU32, time::Duration};
    use tokio::time::{sleep, timeout};

    let payload = data(0, 4 * MIB as usize);
    let seed = Seeder::with_piece_length(vec![("demo.mkv", payload)], MIB as u32).await?;
    // Let the first blocks arrive, but keep the first piece incomplete until the seek.
    seed.session
        .ratelimits
        .set_upload_bps(NonZeroU32::new(256 * 1024));
    let dir = tempfile::tempdir()?;
    let args = Args::parse_from([
        "test",
        "--offline",
        "--memory-mib",
        "1",
        "--path",
        dir.path().to_str().unwrap(),
        "--peer",
        &seed.addr.to_string(),
    ]);
    let engine = Engine::new(Arc::new(args));
    let meta = Metadata::parse(seed.torrent.clone())?;
    let settings = Settings {
        cache_size: MIB,
        ..Default::default()
    };
    let record = Record::new(meta.hash.clone());
    let live = engine
        .start(&meta, &record, &settings, CancellationToken::new())
        .await?;
    let file = meta.file(1).unwrap();
    let initial = live.reader(file, 0, MIB).await?;
    timeout(Duration::from_secs(3), async {
        loop {
            let (_, pieces) = live.cache.snapshot();
            if pieces.get(&0).is_some_and(|p| p.size > 0 && !p.completed) {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("first piece never started downloading");
    drop(initial);

    let offset = 2 * MIB + 99;
    let mut next = live.reader(file, offset, 4096).await?;
    seed.session.ratelimits.set_upload_bps(None);
    // Missing notifications used to make this wait for the five-second peer timer.
    let mut buf = [0; 4096];
    let count = timeout(Duration::from_secs(3), next.read(&mut buf))
        .await
        .expect("seek stalled after cancellation")?;
    assert!(count > 0);
    assert_eq!(&buf[..count], data(offset as usize, count));
    assert!(live.cache.filled() <= MIB);
    drop(next);
    live.close().await;
    engine.stop().await;
    seed.session.stop().await;
    assert_eq!(engine.reserved_bytes(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn seek_can_read_the_index_while_another_reader_holds_a_full_window() -> Result<()> {
    use std::time::Duration;
    use tokio::time::{sleep, timeout};

    const PIECE: u64 = 64 * 1024;
    let seed = Seeder::new(8 * PIECE as usize).await?;
    let meta = Metadata::parse(seed.torrent.clone())?;
    let dir = tempfile::tempdir()?;
    let args = Args::parse_from([
        "test",
        "--offline",
        "--path",
        dir.path().to_str().unwrap(),
        "--peer",
        &seed.addr.to_string(),
    ]);
    let engine = Engine::new(Arc::new(args));
    let settings = Settings {
        cache_size: 3 * PIECE,
        reader_read_a_head: 100,
        ..Default::default()
    };
    let record = Record::new(meta.hash.clone());
    let live = engine
        .start(&meta, &record, &settings, CancellationToken::new())
        .await?;
    let file = meta.file(1).unwrap();
    let mut video = live.reader(file, 0, file.length).await?;
    timeout(Duration::from_secs(3), async {
        while live.cache.verified_in(0, settings.cache_size) < settings.cache_size {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("initial read-ahead never filled the cache");

    // A demuxer can keep the first Range open until it gets the tail index.
    // Both current pieces must fit even when every slot is in a lookahead.
    let offset = file.length - 32;
    let mut index = live.reader(file, offset, 32).await?;
    let mut bytes = [0; 32];
    // Keep the index window open while checking all three slots. At EOF
    // the scheduler can immediately recycle its slot for video read-ahead.
    let count = timeout(Duration::from_secs(2), index.read(&mut bytes[..16]))
        .await
        .expect("the index was blocked by speculative reads")?;
    assert_eq!(count, 16);
    assert_eq!(live.cache.filled(), settings.cache_size);
    assert_eq!(live.cache.verified_in(0, PIECE * 2), PIECE * 2);
    assert_eq!(index.read(&mut bytes[count..]).await?, bytes.len() - count);
    assert_eq!(&bytes[..], data(offset as usize, bytes.len()));
    assert_eq!(video.read(&mut bytes).await?, bytes.len());
    assert_eq!(&bytes[..], data(0, bytes.len()));

    drop(index);
    drop(video);
    live.close().await;
    engine.stop().await;
    seed.session.stop().await;
    assert_eq!(engine.reserved_bytes(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn repeated_range_reads_keep_headers_and_evict_only_a_cold_piece() -> Result<()> {
    const PIECE: u64 = 64 * 1024;
    let seed = Seeder::new(8 * PIECE as usize).await?;
    let meta = Metadata::parse(seed.torrent.clone())?;
    let dir = tempfile::tempdir()?;
    let args = Args::parse_from([
        "test",
        "--offline",
        "--path",
        dir.path().to_str().unwrap(),
        "--peer",
        &seed.addr.to_string(),
    ]);
    let engine = Engine::new(Arc::new(args));
    let settings = Settings {
        cache_size: 3 * PIECE,
        torrent_disconnect_timeout: 6,
        ..Default::default()
    };
    let record = Record::new(meta.hash.clone());
    let live = engine
        .start(&meta, &record, &settings, CancellationToken::new())
        .await?;
    let file = meta.file(1).unwrap();
    // Alternate small Range requests for headers, the index and video.
    // Touch the header again before asking for the fourth distinct piece.
    for piece in [0, 7, 2, 0, 3] {
        let offset = piece * PIECE;
        let mut reader = live.reader(file, offset, 32).await?;
        let mut bytes = [0; 32];
        assert_eq!(reader.read(&mut bytes).await?, bytes.len());
        assert_eq!(&bytes[..], data(offset as usize, 32));
        drop(reader);
        assert!(live.cache.filled() <= settings.cache_size);
    }
    let (filled, pieces) = live.cache.snapshot();
    assert_eq!(filled, settings.cache_size);
    assert_eq!(pieces.keys().copied().collect::<Vec<_>>(), [0, 2, 3]);
    assert!(pieces.values().all(|piece| piece.completed));
    live.close().await;
    engine.stop().await;
    seed.session.stop().await;
    assert_eq!(engine.reserved_bytes(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disk_cache_rechecks_pieces_and_resumes_without_a_peer() -> Result<()> {
    const PIECE: u64 = 64 * 1024;
    let seed = Seeder::new((PIECE * 5 + 137) as usize).await?;
    let meta = Metadata::parse(seed.torrent.clone())?;
    let file = meta.file(1).unwrap();
    let record = Record::new(meta.hash.clone());
    let dir = tempfile::tempdir()?;
    let args = Args::parse_from([
        "test",
        "--offline",
        "--path",
        dir.path().to_str().unwrap(),
        "--peer",
        &seed.addr.to_string(),
    ]);
    let engine = Engine::new(Arc::new(args));
    let mut settings = Settings {
        cache_size: PIECE * 2 + 137,
        use_disk: true,
        remove_cache_on_drop: false,
        torrent_disconnect_timeout: 4,
        ..Default::default()
    };
    let live = engine
        .start(&meta, &record, &settings, CancellationToken::new())
        .await?;
    for offset in [PIECE * 5, 0, PIECE * 3] {
        let mut reader = live.reader(file, offset, 32).await?;
        let mut block = [0; 32];
        assert_eq!(reader.read(&mut block).await?, block.len());
        assert_eq!(&block[..], data(offset as usize, 32));
    }
    assert_eq!(live.cache.filled(), settings.cache_size);
    live.close().await;
    engine.stop().await;
    seed.session.stop().await;

    let path = dir
        .path()
        .join("cache")
        .join(format!("CrabServer-{}.cache", meta.hash));
    let mut payload = std::fs::read(&path)?;
    // Only the final fractional slot is corrupt.
    *payload.last_mut().unwrap() ^= 1;
    std::fs::write(&path, payload)?;
    let live = engine
        .start(&meta, &record, &settings, CancellationToken::new())
        .await?;
    live.handle.wait_until_initialized().await?;
    assert_eq!(live.cache.filled(), PIECE * 2);
    assert_eq!(live.handle.stats().progress_bytes, PIECE * 2);
    assert_eq!(live.cache.verified_in(PIECE * 5, 137), 0);
    let mut reader = live.reader(file, PIECE * 3, 32).await?;
    let mut block = [0; 32];
    assert_eq!(reader.read(&mut block).await?, block.len());
    assert_eq!(&block[..], data(PIECE as usize * 3, 32));
    drop(reader);
    live.close().await;
    engine.stop().await;

    settings.cache_size = PIECE;
    let live = engine
        .start(&meta, &record, &settings, CancellationToken::new())
        .await?;
    assert_eq!(live.cache.filled(), 0);
    assert!(std::fs::metadata(&path)?.len() < PIECE);
    live.close().await;
    engine.stop().await;

    let unrelated = [1; 100];
    std::fs::write(&path, unrelated)?;
    assert!(
        engine
            .start(&meta, &record, &settings, CancellationToken::new())
            .await
            .is_err()
    );
    assert_eq!(std::fs::read(&path)?, unrelated);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_peer_resolves_magnet_and_streams_past_cache_end() -> Result<()> {
    stream_past_cache_end(false, false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn encrypted_peer_resolves_magnet_and_streams_past_cache_end() -> Result<()> {
    stream_past_cache_end(true, true).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn default_client_resolves_and_streams_from_an_encrypted_only_peer() -> Result<()> {
    stream_past_cache_end(true, false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn default_listener_accepts_a_peer_requiring_mse() -> Result<()> {
    stream_past_cache_end(false, true).await
}

async fn stream_past_cache_end(seed_requires_mse: bool, force_encrypt: bool) -> Result<()> {
    let len = 4 * MIB as usize + 139;
    let seed =
        Seeder::with_protocol(vec![("Demo.mp4", data(0, len))], 65536, seed_requires_mse).await?;
    if seed_requires_mse {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut plain = tokio::net::TcpStream::connect(seed.addr).await?;
        plain.write_all(b"\x13BitTorrent protocol").await?;
        let mut response = [0; 20];
        let read =
            tokio::time::timeout(std::time::Duration::from_secs(2), plain.read(&mut response));
        assert_eq!(read.await??, 0, "plain handshake should be refused");
    }
    let dir = tempfile::tempdir()?;
    let args = Args::parse_from([
        "test",
        "--offline",
        "--memory-mib",
        "1",
        "--path",
        dir.path().to_str().unwrap(),
        "--peer",
        &seed.addr.to_string(),
    ]);
    let settings = Settings {
        cache_size: MIB / 2,
        torrent_disconnect_timeout: 6,
        force_encrypt,
        ..Default::default()
    };
    let engine = Engine::new(Arc::new(args));
    let meta = Metadata::parse(seed.torrent.clone())?;
    let record = Record {
        hash: meta.hash.clone(),
        name: meta.name,
        timestamp: 0,
        torrent_size: meta.total,
        labels: Labels::default(),
        media_kind: None,
        trackers: vec![],
        peers: vec![],
        private: false,
    };
    let resolved =
        tokio::time::timeout(settings.timeout(), engine.resolve(&record, &settings)).await??;
    assert_eq!(resolved.hash, record.hash);
    let cancel = CancellationToken::new();
    let live = engine
        .start(&resolved, &record, &settings, cancel.clone())
        .await?;
    let file = resolved.file(1).unwrap();
    live.handle.wait_until_initialized().await?;
    assert_eq!(live.cache.filled(), 0);
    for (offset, amount) in [
        (0, 40),
        (len - 100, 100),
        (len / 2, 10000),
        (0, len),
        (40, 100),
    ] {
        let mut reader = live.reader(file, offset as u64, amount as u64).await?;
        let mut buffer = vec![0_u8; 100_000];
        let mut received = 0;
        loop {
            let count = reader.read(&mut buffer).await.map_err(|err| {
                anyhow::anyhow!(
                    "read at {}: {err}, {:?}, {:?}",
                    offset + received,
                    live.cache.snapshot(),
                    live.handle.stats()
                )
            })?;
            if count == 0 {
                break;
            }
            assert!(buffer[..count] == data(offset + received, count));
            received += count;
            assert!(live.cache.filled() <= settings.cache_size);
        }
        assert_eq!(received, amount);
    }
    assert!(live.readers().is_empty());
    assert_eq!(engine.reserved_bytes(), settings.cache_size);
    live.close().await;
    assert!(cancel.is_cancelled());
    drop(live);
    engine.stop().await;
    seed.session.stop().await;
    assert_eq!(engine.reserved_bytes(), 0);
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 0);
    Ok(())
}

fn http_announce_key(query: &str) -> u32 {
    assert!(query.split('&').any(|p| p == "passkey=a%2Bb"));
    let mut keys = query.split('&').filter_map(|p| p.strip_prefix("key="));
    let key = keys.next().expect("missing tracker key");
    assert_eq!(keys.next(), None, "duplicate tracker key");
    key.parse().expect("invalid tracker key")
}

async fn udp_announce_key(udp: tokio::net::UdpSocket, seed: u16, hash: Vec<u8>) -> Result<u32> {
    let mut buf = [0; 2048];
    loop {
        let (len, sender) = udp.recv_from(&mut buf).await?;
        let request = &buf[..len];
        let reply = tracker_reply(request, seed, &hash);
        udp.send_to(&reply, sender).await?;
        if request[8..12] == 1_u32.to_be_bytes() {
            // BEP 15 places the announce key after the optional IPv4 address.
            return Ok(u32::from_be_bytes(request[88..92].try_into()?));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn discovers_seed_via_http_tracker_with_live_peer_listener() -> Result<()> {
    use axum::{Router, extract::RawQuery, routing::get};
    use std::time::Duration;
    use tokio::net::{TcpListener, UdpSocket};
    use tokio::sync::mpsc;
    use tokio_util::task::AbortOnDropHandle;

    let seed = Seeder::new(MIB as usize + 139).await?;
    let tracker = TcpListener::bind("127.0.0.1:0").await?;
    let address = tracker.local_addr()?;
    let (observed, mut requests) = mpsc::unbounded_channel();
    let port = seed.addr.port();
    let app = Router::new().route(
        "/announce",
        get(move |RawQuery(query): RawQuery| {
            observed.send(query.unwrap()).unwrap();
            async move {
                let mut response = b"d8:intervali120e5:peers6:".to_vec();
                response.extend([127, 0, 0, 1]);
                response.extend(port.to_be_bytes());
                response.push(b'e');
                response
            }
        }),
    );
    let _tracker =
        AbortOnDropHandle::new(tokio::spawn(async move { axum::serve(tracker, app).await }));
    let dir = tempfile::tempdir()?;
    let args = Args::parse_from([
        "test",
        "--allow-local-sources",
        "--path",
        dir.path().to_str().unwrap(),
    ]);
    let settings = Settings {
        cache_size: MIB / 2,
        torrent_disconnect_timeout: 8,
        disable_dht: true,
        retrackers_mode: 0,
        ..Default::default()
    };
    let engine = Engine::new(Arc::new(args));
    let meta = Metadata::parse(seed.torrent.clone())?;
    let mut record = Record {
        hash: meta.hash.clone(),
        name: meta.name,
        timestamp: 0,
        torrent_size: meta.total,
        labels: Labels::default(),
        media_kind: None,
        trackers: vec![format!("http://{address}/announce?passkey=a%2Bb")],
        peers: vec![],
        private: false,
    };
    let resolved =
        tokio::time::timeout(settings.timeout(), engine.resolve(&record, &settings)).await??;
    assert_eq!(resolved.hash, record.hash);
    let magnet_key = http_announce_key(&requests.try_recv()?);

    // Introduce a second tracker only at playback. Both protocols must
    // announce with the key already used to resolve this magnet.
    let udp = UdpSocket::bind("127.0.0.1:0").await?;
    record
        .trackers
        .push(format!("udp://{}/announce", udp.local_addr()?));
    let hash = hex::decode(&record.hash)?;
    let udp_key = AbortOnDropHandle::new(tokio::spawn(udp_announce_key(udp, port, hash)));

    let live = engine
        .start(&resolved, &record, &settings, CancellationToken::new())
        .await?;
    let mut reader = live.reader(resolved.file(1).unwrap(), 12345, 8192).await?;
    let mut buffer = vec![0; 8192];
    let length = reader.read(&mut buffer).await?;
    assert_eq!(buffer[..length], data(12345, length));
    let stream = tokio::time::timeout(Duration::from_secs(3), requests.recv())
        .await?
        .expect("missing announce after magnet resolution");
    assert_eq!(magnet_key, http_announce_key(&stream));
    let udp_key = tokio::time::timeout(Duration::from_secs(3), udp_key)
        .await
        .expect("missing UDP announce")??;
    assert_eq!(magnet_key, udp_key);
    drop(reader);
    live.close().await;
    engine.stop().await;
    seed.session.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_tracker_is_closed_before_accepting_a_healthy_gzip_reply() -> Result<()> {
    use flate2::{Compression, write::GzEncoder};
    use std::{io::Write, time::Duration};
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::{TcpListener, TcpStream},
    };

    async fn accept(tracker: TcpListener) -> Result<TcpStream> {
        let (mut socket, _) = tracker.accept().await?;
        let mut lines = BufReader::new(&mut socket).lines();
        while let Some(line) = lines.next_line().await? {
            if line.is_empty() {
                break;
            }
        }
        Ok(socket)
    }

    let dir = tempfile::tempdir()?;
    let args = Args::parse_from([
        "test",
        "--path",
        dir.path().to_str().unwrap(),
        "--allow-local-sources",
    ]);
    let settings = Settings {
        disable_dht: true,
        retrackers_mode: 0,
        ..Default::default()
    };
    let engine = Engine::new(Arc::new(args));
    let seed = Seeder::new(MIB as usize + 139).await?;
    let mut record = Record::new(Metadata::parse(seed.torrent.clone())?.hash);
    let oversized = TcpListener::bind("127.0.0.1:0").await?;
    let healthy = TcpListener::bind("127.0.0.1:0").await?;
    for listener in [&oversized, &healthy] {
        record
            .trackers
            .push(format!("http://{}/announce", listener.local_addr()?));
    }

    let trackers = async {
        // Send only headers. Automatic gzip decoding would hide this length.
        let mut first = accept(oversized).await?;
        first
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 131073\r\n\r\n",
            )
            .await?;
        assert_eq!(first.read(&mut [0]).await?, 0);

        let mut second = accept(healthy).await?;
        let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
        gzip.write_all(b"d8:intervali120e5:peers6:")?;
        gzip.write_all(&[127, 0, 0, 1])?;
        gzip.write_all(&seed.addr.port().to_be_bytes())?;
        gzip.write_all(b"e")?;
        let body = gzip.finish()?;
        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        second.write_all(headers.as_bytes()).await?;
        second.write_all(&body).await?;
        Ok::<_, anyhow::Error>(())
    };
    let (_, metadata) = tokio::time::timeout(Duration::from_secs(8), async {
        tokio::try_join!(trackers, engine.resolve(&record, &settings))
    })
    .await??;
    assert_eq!(metadata.hash, record.hash);
    engine.stop().await;
    seed.session.stop().await;
    Ok(())
}

/// The magnet's tracker never answers. The only reachable tracker is in the
/// configured list and, like a seed-filtering tracker, sends no seeds to seeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn magnet_uses_http_fallback_when_udp_is_unreachable() -> Result<()> {
    use axum::{Router, extract::RawQuery, routing::get};
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::net::{TcpListener, UdpSocket};
    use tokio_util::task::AbortOnDropHandle;

    let seed = Seeder::new(MIB as usize + 139).await?;
    let port = seed.addr.port();
    let silent = UdpSocket::bind("127.0.0.1:0").await?;
    let tracker = TcpListener::bind("127.0.0.1:0").await?;
    let address = tracker.local_addr()?;
    let announced = Arc::new(AtomicU64::new(0));
    let captured = announced.clone();
    let app = Router::new().route(
        "/ann",
        get(move |RawQuery(query): RawQuery| {
            let captured = captured.clone();
            async move {
                let query = query.unwrap_or_default();
                let mut params = url::form_urlencoded::parse(query.as_bytes());
                let left = params
                    .find(|(key, _)| key == "left")
                    .and_then(|(_, value)| value.parse::<u64>().ok())
                    .unwrap_or(0);
                captured.store(left, Ordering::Relaxed);
                if left == 0 || !query.split('&').any(|part| part == "magnet") {
                    return b"d8:intervali120e5:peers0:e".to_vec();
                }
                let mut response = b"d8:intervali120e5:peers6:".to_vec();
                response.extend([127, 0, 0, 1]);
                response.extend(port.to_be_bytes());
                response.push(b'e');
                response
            }
        }),
    );
    let _tracker =
        AbortOnDropHandle::new(tokio::spawn(async move { axum::serve(tracker, app).await }));
    let dir = tempfile::tempdir()?;
    let args = Args::parse_from([
        "test",
        "--path",
        dir.path().to_str().unwrap(),
        "--allow-local-sources",
        "--dht-bootstrap",
        &silent.local_addr()?.to_string(),
    ]);
    let settings = Settings {
        default_trackers: format!("http://{address}/ann?magnet"),
        ..Default::default()
    };
    let engine = Engine::new(Arc::new(args));
    let mut record = Record::new(Metadata::parse(seed.torrent.clone())?.hash);
    record.trackers = vec![format!("udp://{}/announce", silent.local_addr()?)];
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        engine.resolve(&record, &settings),
    )
    .await;
    assert_ne!(
        announced.load(Ordering::Relaxed),
        0,
        "magnet announced as a seed"
    );
    let metadata = result??;
    assert_eq!(metadata.hash, record.hash);
    assert_eq!(metadata.files.len(), 1);
    assert_eq!(metadata.trackers, record.trackers);
    engine.stop().await;
    seed.session.stop().await;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Discovery {
    Dht,
    Tracker,
}

/// A single loopback DHT node returns itself on find_node and the test
/// seed on get_peers. Echo the transaction ID from the actual query.
fn dht_reply(request: &[u8], node: u16, seed: u16, hash: &[u8]) -> Vec<u8> {
    let at = request.windows(5).rposition(|v| v == b"1:t2:").unwrap();
    let mut reply = b"d1:rd2:id20:12345678901234567890".to_vec();
    if request.windows(9).any(|v| v == b"find_node") {
        reply.extend(b"5:nodes26:12345678901234567890");
        reply.extend([127, 0, 0, 1]);
        reply.extend(node.to_be_bytes());
    } else if request.windows(9).any(|v| v == b"get_peers") {
        assert!(request.windows(20).any(|v| v == hash));
        reply.extend(b"5:token4:abcd6:valuesl6:");
        reply.extend([127, 0, 0, 1]);
        reply.extend(seed.to_be_bytes());
        reply.push(b'e');
    }
    reply.extend(b"e1:t2:");
    reply.extend(&request[at + 5..at + 7]);
    reply.extend(b"1:y1:re");
    reply
}

/// Minimal BEP 15 connect/announce exchange with one compact IPv4 seed.
fn tracker_reply(request: &[u8], seed: u16, hash: &[u8]) -> Vec<u8> {
    let mut reply = request[8..16].to_vec();
    match u32::from_be_bytes(request[8..12].try_into().unwrap()) {
        0 => reply.extend(42_u64.to_be_bytes()),
        1 => {
            assert_eq!(request[..8], 42_u64.to_be_bytes());
            assert_eq!(&request[16..36], hash);
            reply.extend(600_u32.to_be_bytes());
            reply.extend(0_u32.to_be_bytes());
            reply.extend(1_u32.to_be_bytes());
            // BEP 15: a peer reporting no bytes left already has the file.
            let left = u64::from_be_bytes(request[64..72].try_into().unwrap());
            if left != 0 {
                reply.extend([127, 0, 0, 1]);
                reply.extend(seed.to_be_bytes());
            }
        }
        action => panic!("unexpected UDP tracker action {action}"),
    }
    reply
}

async fn discover(discovery: Discovery) -> Result<()> {
    use tokio::net::UdpSocket;
    use tokio_util::task::AbortOnDropHandle;

    let seed = Seeder::new(MIB as usize + 139).await?;
    let hash = Metadata::parse(seed.torrent.clone())?.hash;
    let bytes = hex::decode(&hash)?;
    let socket = UdpSocket::bind("127.0.0.1:0").await?;
    let node = socket.local_addr()?;
    let port = seed.addr.port();
    let _mock = AbortOnDropHandle::new(tokio::spawn(async move {
        let mut buf = [0; 2048];
        while let Ok((len, sender)) = socket.recv_from(&mut buf).await {
            let request = &buf[..len];
            let reply = match discovery {
                Discovery::Dht => dht_reply(request, node.port(), port, &bytes),
                Discovery::Tracker => tracker_reply(request, port, &bytes),
            };
            socket.send_to(&reply, sender).await.unwrap();
        }
    }));
    // One unreachable bootstrap node must not delay the working one.
    let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
    let dir = tempfile::tempdir()?;
    let args = Args::parse_from([
        "test",
        "--allow-local-sources",
        "--path",
        dir.path().to_str().unwrap(),
        "--torrentaddr",
        "127.0.0.1:0",
        "--dht-bootstrap",
        &silent.local_addr()?.to_string(),
        "--dht-bootstrap",
        &node.to_string(),
    ]);
    let settings = Settings {
        cache_size: MIB / 2,
        torrent_disconnect_timeout: 8,
        disable_dht: discovery == Discovery::Tracker,
        retrackers_mode: 0,
        ..Default::default()
    };
    let engine = Engine::new(Arc::new(args));
    let mut record = Record::new(hash);
    if discovery == Discovery::Tracker {
        record.trackers.push(format!("udp://{node}/announce"));
    }
    let metadata =
        tokio::time::timeout(settings.timeout(), engine.resolve(&record, &settings)).await??;
    assert_eq!(metadata.hash, record.hash);
    let live = engine
        .start(&metadata, &record, &settings, CancellationToken::new())
        .await?;
    let mut reader = live
        .reader(metadata.file(1).unwrap(), MIB - 81, 212)
        .await?;
    let mut bytes = vec![0; 212];
    let mut done = 0;
    while done < bytes.len() {
        let count = reader.read(&mut bytes[done..]).await?;
        assert!(count > 0);
        done += count;
    }
    assert_eq!(bytes, data(MIB as usize - 81, 212));
    drop(reader);
    live.close().await;
    engine.stop().await;
    seed.session.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn discovers_seed_via_private_dht_without_trackers() -> Result<()> {
    discover(Discovery::Dht).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn discovers_seed_via_udp_tracker_without_dht() -> Result<()> {
    discover(Discovery::Tracker).await
}
