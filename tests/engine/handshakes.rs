use std::{sync::Arc, time::Duration};

use anyhow::Result;
use clap::Parser;
use crabserver::{
    config::{Args, Settings},
    engine::Engine,
    metainfo::{Metadata, Record},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional},
    net::{TcpListener, TcpStream, UdpSocket},
    task::JoinSet,
    time::timeout,
};

use super::common::{Seeder, data};

const HEADER: &[u8] = b"\x13BitTorrent protocol";

fn offline_engine(dir: &tempfile::TempDir) -> Engine {
    let args = Args::parse_from(["test", "--offline", "--path", dir.path().to_str().unwrap()]);
    Engine::new(Arc::new(args))
}

// Hold the first connection open until the client tries MSE. Only one
// connection is then forwarded to a real local seeder.
async fn delayed_handshake(encrypted_seed: bool) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let engine = offline_engine(&dir);
    let seed = Seeder::with_protocol(
        vec![("Demo.mp4", data(0, 256 * 1024))],
        65536,
        encrypted_seed,
    )
    .await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mut record = Record::new(Metadata::parse(seed.torrent.clone())?.hash);
    record.peers.push(listener.local_addr()?);

    let forward = async {
        let (mut first, _) = listener.accept().await?;
        let mut request = [0; 68];
        first.read_exact(&mut request).await?;
        assert!(request.starts_with(HEADER));
        let (mut retry, _) = listener.accept().await?;
        let mut backend = TcpStream::connect(seed.addr).await?;
        if encrypted_seed {
            copy_bidirectional(&mut retry, &mut backend).await?;
            assert_eq!(
                first.read(&mut request).await?,
                0,
                "losing socket still open"
            );
        } else {
            drop(retry);
            backend.write_all(&request).await?;
            copy_bidirectional(&mut first, &mut backend).await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let settings = Settings::default();
    let (meta, _) = timeout(Duration::from_secs(6), async {
        tokio::try_join!(engine.resolve(&record, &settings), forward)
    })
    .await??;
    assert_eq!(meta.hash, record.hash);
    assert_eq!(meta.peers, record.peers);
    engine.stop().await;
    seed.session.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn silent_plain_handshake_allows_encrypted_metadata_before_timeout() -> Result<()> {
    delayed_handshake(true).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn slow_plain_peer_can_still_send_metadata_after_mse_fails() -> Result<()> {
    delayed_handshake(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn silent_retries_do_not_starve_the_next_magnet_peer() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let engine = offline_engine(&dir);
    let seed = Seeder::with_protocol(vec![("Demo.mp4", data(0, 256 * 1024))], 65536, true).await?;
    let mut record = Record::new(Metadata::parse(seed.torrent.clone())?.hash);
    let mut connections = JoinSet::new();
    // Whichever addresses the resolver chooses first, they occupy the entire
    // retry budget. Only the next one can actually supply metadata.
    for _ in 0..17 {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        record.peers.push(listener.local_addr()?);
        connections.spawn(async move {
            let (first, _) = listener.accept().await?;
            let (retry, _) = listener.accept().await?;
            Ok::<_, std::io::Error>((first, retry))
        });
    }

    let forward_last = async {
        let mut silent = Vec::new();
        while let Some(pair) = connections.join_next().await {
            let (first, mut retry) = pair??;
            if !connections.is_empty() {
                silent.push((first, retry));
                continue;
            }
            let mut backend = TcpStream::connect(seed.addr).await?;
            copy_bidirectional(&mut retry, &mut backend).await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let settings = Settings::default();
    let (meta, _) = timeout(Duration::from_secs(9), async {
        tokio::try_join!(engine.resolve(&record, &settings), forward_last)
    })
    .await??;
    assert_eq!(meta.hash, record.hash);
    engine.stop().await;
    seed.session.stop().await;
    Ok(())
}

async fn reject_once(
    force_encrypt: bool,
    exchange: impl AsyncFnOnce(TcpStream) -> Result<()>,
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let engine = offline_engine(&dir);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mut record = Record::new("12".repeat(20));
    record.peers.push(listener.local_addr()?);
    let settings = Settings {
        force_encrypt,
        ..Default::default()
    };
    let reject = async {
        let (socket, _) = listener.accept().await?;
        exchange(socket).await
    };
    let (result, rejected) = timeout(Duration::from_secs(3), async {
        tokio::join!(engine.resolve(&record, &settings), reject)
    })
    .await?;
    rejected?;
    assert!(result.is_err());
    assert!(
        timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err()
    );
    engine.stop().await;
    Ok(())
}

#[tokio::test]
async fn mandatory_encryption_never_retries_in_plaintext() -> Result<()> {
    reject_once(true, async |mut socket| {
        let mut prefix = [0; 20];
        socket.read_exact(&mut prefix).await?;
        assert_ne!(prefix, HEADER);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn early_mse_greeting_uses_the_original_socket() -> Result<()> {
    reject_once(false, async |mut socket| {
        // The first fragment alone may look like an ordinary greeting.
        socket.write_all(&HEADER[..1]).await?;
        tokio::task::yield_now().await;
        socket.write_all(&[0x55; 19]).await?;
        let mut prefix = [0; 20];
        socket.read_exact(&mut prefix).await?;
        assert_ne!(prefix, HEADER);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn wrong_torrent_does_not_trigger_a_second_connection() -> Result<()> {
    reject_once(false, async |mut socket| {
        let mut request = [0; 68];
        socket.read_exact(&mut request).await?;
        assert!(request.starts_with(HEADER));
        request[28] ^= 1; // Different info hash.
        request[48] ^= 1; // Different peer ID.
        socket.write_all(&request).await?;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn our_own_peer_id_does_not_trigger_a_second_connection() -> Result<()> {
    reject_once(false, async |mut socket| {
        let mut request = [0; 68];
        socket.read_exact(&mut request).await?;
        assert!(request.starts_with(HEADER));
        socket.write_all(&request).await?;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn partial_greeting_is_preserved_when_the_peer_waits_for_our_header() -> Result<()> {
    reject_once(false, async |mut socket| {
        socket.write_all(&HEADER[..5]).await?;
        let mut request = [0; 68];
        socket.read_exact(&mut request).await?;
        assert!(request.starts_with(HEADER));
        // Echoing the rest must be recognized as our own ID. Losing the first
        // fragment would cause a short read and an unnecessary MSE retry.
        socket.write_all(&request[5..]).await?;
        Ok(())
    })
    .await
}

fn network_engine(dir: &tempfile::TempDir) -> Result<Engine> {
    let mut args = Args::local(0, dir.path())?;
    args.torrentaddr = Some("127.0.0.1:0".parse()?);
    Ok(Engine::new(Arc::new(args)))
}

fn direct_only() -> Settings {
    Settings {
        disable_dht: true,
        retrackers_mode: 2,
        ..Default::default()
    }
}

// Keep the start of each direction to distinguish a direct handshake from
// a plaintext BitTorrent greeting sent after a successful MSE exchange.
async fn forward_greeting(
    mut reader: tokio::net::tcp::ReadHalf<'_>,
    mut writer: tokio::net::tcp::WriteHalf<'_>,
) -> std::io::Result<Vec<u8>> {
    let mut prefix = Vec::new();
    let mut buf = [0; 4096];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            writer.shutdown().await?;
            return Ok(prefix);
        }
        let keep = n.min(buf.len() - prefix.len());
        prefix.extend_from_slice(&buf[..keep]);
        writer.write_all(&buf[..n]).await?;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn mse_allows_plaintext_payload_only_when_both_peers_allow_it() -> Result<()> {
    for (force_encrypt, seed_forced) in [(false, false), (true, false), (false, true), (true, true)]
    {
        let dir = tempfile::tempdir()?;
        let engine = network_engine(&dir)?;
        let settings = Settings {
            force_encrypt,
            disable_utp: true,
            ..direct_only()
        };
        let seed =
            Seeder::with_protocol(vec![("Demo.mp4", data(0, 256 * 1024))], 65536, seed_forced)
                .await?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let mut record = Record::new(Metadata::parse(seed.torrent.clone())?.hash);
        record.peers.push(listener.local_addr()?);

        let forward = async {
            let (mut client, _) = listener.accept().await?;
            let mut backend = TcpStream::connect(seed.addr).await?;
            let (from_client, to_client) = client.split();
            let (from_seed, to_seed) = backend.split();
            Ok::<_, anyhow::Error>(tokio::try_join!(
                forward_greeting(from_client, to_seed),
                forward_greeting(from_seed, to_client)
            )?)
        };
        let (meta, (request, response)) = timeout(Duration::from_secs(5), async {
            tokio::try_join!(engine.resolve(&record, &settings), forward)
        })
        .await??;
        assert_eq!(meta.hash, record.hash);
        for prefix in [request, response] {
            assert!(!prefix.starts_with(HEADER), "expected MSE first");
            assert_eq!(
                prefix.windows(HEADER.len()).any(|bytes| bytes == HEADER),
                !force_encrypt && !seed_forced,
                "client forced={force_encrypt}, seed forced={seed_forced}"
            );
        }
        tokio::join!(engine.stop(), seed.session.stop());
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn online_peer_starts_with_mse_and_falls_back_to_plain_on_rejection() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let engine = network_engine(&dir)?;
    let seed = Seeder::new(256 * 1024).await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mut record = Record::new(Metadata::parse(seed.torrent.clone())?.hash);
    record.peers.push(listener.local_addr()?);
    let forward = async {
        let (mut encrypted, _) = listener.accept().await?;
        let mut prefix = [0; 20];
        encrypted.read_exact(&mut prefix).await?;
        assert_ne!(prefix, HEADER);
        drop(encrypted);

        let (mut plain, _) = listener.accept().await?;
        plain.read_exact(&mut prefix).await?;
        assert_eq!(prefix, HEADER);
        let mut backend = TcpStream::connect(seed.addr).await?;
        backend.write_all(&prefix).await?;
        copy_bidirectional(&mut plain, &mut backend).await?;
        Ok::<_, anyhow::Error>(())
    };
    let settings = Settings {
        disable_utp: true,
        ..direct_only()
    };
    let (meta, _) = timeout(Duration::from_secs(5), async {
        tokio::try_join!(engine.resolve(&record, &settings), forward)
    })
    .await??;
    assert_eq!(meta.hash, record.hash);
    engine.stop().await;
    seed.session.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quick_tcp_handshake_does_not_open_a_second_transport() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let engine = network_engine(&dir)?;
    let seed = Seeder::new(256 * 1024).await?;
    // Some dual-protocol seeds reject subsequent connections from a client
    // that abandoned a second handshake before it finished.
    let udp = UdpSocket::bind(seed.addr).await?;
    let mut record = Record::new(Metadata::parse(seed.torrent.clone())?.hash);
    record.peers.push(seed.addr);
    let settings = direct_only();
    timeout(Duration::from_secs(5), async {
        let meta = engine.resolve(&record, &settings).await?;
        super::read_first_piece(&engine, &meta, &record, &settings).await
    })
    .await??;
    let mut packet = [0; 64];
    assert!(
        timeout(Duration::from_millis(100), udp.recv(&mut packet))
            .await
            .is_err()
    );
    engine.stop().await;
    seed.session.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn progressing_mse_handshake_does_not_race_a_second_transport() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let engine = network_engine(&dir)?;
    let seed = Seeder::new(256 * 1024).await?;
    let tcp = TcpListener::bind("127.0.0.1:0").await?;
    let udp = UdpSocket::bind(tcp.local_addr()?).await?;
    let mut record = Record::new(Metadata::parse(seed.torrent.clone())?.hash);
    record.peers.push(tcp.local_addr()?);

    // Each reply arrives in time, but the complete handshake spans several
    // round trips and exceeds the fallback delay. No uTP probe is needed.
    let forward = async {
        let (mut client, _) = tcp.accept().await?;
        let mut backend = TcpStream::connect(seed.addr).await?;
        let (mut incoming, mut to_client) = client.split();
        let (mut replies, mut to_seed) = backend.split();
        let delayed_replies = async {
            let mut buf = [0; 4096];
            loop {
                let n = replies.read(&mut buf).await?;
                if n == 0 {
                    return Ok::<(), std::io::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(400)).await;
                to_client.write_all(&buf[..n]).await?;
            }
        };
        tokio::select! {
            result = tokio::io::copy(&mut incoming, &mut to_seed) => {
                result?;
            }
            result = delayed_replies => result?,
        }
        Ok::<_, anyhow::Error>(())
    };
    let settings = direct_only();
    let (meta, _) = timeout(Duration::from_secs(8), async {
        tokio::try_join!(engine.resolve(&record, &settings), forward)
    })
    .await??;
    assert_eq!(meta.hash, record.hash);
    let mut packet = [0; 64];
    assert!(
        timeout(Duration::from_millis(100), udp.recv(&mut packet))
            .await
            .is_err()
    );
    engine.stop().await;
    seed.session.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn responsive_utp_peer_beats_an_established_but_silent_tcp_socket() -> Result<()> {
    let seed = Seeder::with_transport(
        vec![("Demo.mp4", data(0, 256 * 1024))],
        65536,
        false,
        librqbit::ListenerMode::UtpOnly,
    )
    .await?;
    // A TCP proxy accepts connections to the same endpoint but never responds.
    let tcp = TcpListener::bind(seed.addr).await?;
    let mut record = Record::new(Metadata::parse(seed.torrent.clone())?.hash);
    record.peers.push(seed.addr);
    for force_encrypt in [false, true] {
        let dir = tempfile::tempdir()?;
        let engine = network_engine(&dir)?;
        let settings = Settings {
            force_encrypt,
            ..direct_only()
        };
        let (meta, _) = timeout(Duration::from_secs(5), async {
            tokio::try_join!(engine.resolve(&record, &settings), async {
                Ok::<_, anyhow::Error>(tcp.accept().await?)
            })
        })
        .await??;
        assert_eq!(meta.hash, record.hash);
        timeout(
            Duration::from_secs(5),
            super::read_first_piece(&engine, &meta, &record, &settings),
        )
        .await??;
        engine.stop().await;
    }
    seed.session.stop().await;
    Ok(())
}
