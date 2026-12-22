use std::{net::SocketAddr, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail};
use crabserver::{
    config::{Args, Settings},
    engine::Engine,
    library::Library,
    links::Source,
    metainfo::{Metadata, Record, torrent_envelope},
};
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

use super::common::Seeder;

pub(super) async fn handshake(listener: &TcpListener) -> Result<(TcpStream, u8)> {
    handshake_for(listener, b"6:ut_pexi").await
}

/// A plain-only peer closes an MSE attempt and responds to the ordinary
/// handshake. Read the actual extension id instead of assuming a fixed number.
async fn handshake_for(listener: &TcpListener, prefix: &[u8]) -> Result<(TcpStream, u8)> {
    for _ in 0..2 {
        let (mut socket, _) = listener.accept().await?;
        let mut header = [0; 68];
        socket.read_exact(&mut header).await?;
        if &header[..20] != b"\x13BitTorrent protocol" {
            continue;
        }
        header[48..].fill(42);
        socket.write_all(&header).await?;
        let length = socket.read_u32().await? as usize;
        assert!((3..=4096).contains(&length));
        let mut message = vec![0; length];
        socket.read_exact(&mut message).await?;
        assert_eq!(&message[..2], &[20, 0]);
        let index = message
            .windows(prefix.len())
            .position(|field| field == prefix)
            .context("missing extension declaration")?;
        let value = message[index + prefix.len()..]
            .split(|b| *b == b'e')
            .next()
            .unwrap();
        return Ok((socket, std::str::from_utf8(value)?.parse()?));
    }
    bail!("plain handshake was never attempted")
}

async fn extended(socket: &mut TcpStream, id: u8, body: &[u8]) -> Result<()> {
    socket.write_u32((body.len() + 2) as u32).await?;
    socket.write_all(&[20, id]).await?;
    socket.write_all(body).await?;
    Ok(())
}

fn compact(addr: SocketAddr) -> [u8; 6] {
    assert!(addr.ip().is_loopback() && addr.is_ipv4());
    let [hi, lo] = addr.port().to_be_bytes();
    [127, 0, 0, 1, hi, lo]
}

fn settings() -> Settings {
    Settings {
        disable_dht: true,
        disable_utp: true,
        retrackers_mode: 2,
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn metadata_less_peer_can_supply_a_seed_after_the_initial_stream_ends() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut args = Args::local(0, dir.path())?;
    args.allow_local_sources = true;
    args.torrentaddr = Some("127.0.0.1:0".parse()?);
    let engine = Engine::new(Arc::new(args));
    let seed = Seeder::new(256 * 1024).await?;
    let relay = TcpListener::bind("127.0.0.1:0").await?;
    let dropped = TcpListener::bind("127.0.0.1:0").await?;
    let mut record = Record::new(Metadata::parse(seed.torrent.clone())?.hash);
    record.peers.push(relay.local_addr()?);

    let exchange = async {
        let (mut socket, id) = handshake(&relay).await?;
        assert_ne!(id, 0);
        // No metadata_size. The only route to a seed is this PEX message.
        extended(&mut socket, 0, b"d1:md6:ut_pexi1eee").await?;
        let mut list = b"d5:added18:".to_vec();
        list.extend(compact(relay.local_addr()?));
        list.extend(compact(seed.addr));
        list.extend(compact(seed.addr));
        list.extend(b"7:dropped6:");
        list.extend(compact(dropped.local_addr()?));
        list.push(b'e');
        extended(&mut socket, id, &list).await?;
        // End the PEX stream, but drain the client's Unchoke. Dropping a socket
        // with unread data can reset the connection and discard the final list.
        socket.shutdown().await?;
        tokio::io::copy(&mut socket, &mut tokio::io::sink()).await?;
        Ok(())
    };
    let config = settings();
    let (meta, _) = timeout(Duration::from_secs(5), async {
        tokio::try_join!(engine.resolve(&record, &config), exchange)
    })
    .await??;
    assert_eq!(meta.hash, record.hash);
    assert_eq!(meta.peers, [seed.addr, relay.local_addr()?]);
    timeout(
        Duration::from_secs(5),
        super::read_first_piece(&engine, &meta, &record, &config),
    )
    .await??;
    assert!(
        timeout(Duration::from_millis(100), dropped.accept())
            .await
            .is_err()
    );
    engine.stop().await;
    seed.session.stop().await;
    Ok(())
}

#[tokio::test]
async fn disabling_pex_restarts_an_unresolved_magnet_on_the_next_request() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut args = Args::local(0, dir.path())?;
    args.torrentaddr = Some("127.0.0.1:0".parse()?);
    args.allow_local_sources = true;
    let library = Library::open(args)?;
    let initial = json!({
        "DisableDHT": true,
        "DisableUTP": true,
        "RetrackersMode": 2,
    });
    library.update_settings(Some(initial)).await?;
    let peer = TcpListener::bind("127.0.0.1:0").await?;
    let source = Source {
        hash: "ab".repeat(20),
        peers: vec![peer.local_addr()?],
        ..Default::default()
    };
    let pending = library.add(source, Default::default(), false).await?;
    let (mut original, pex) = timeout(Duration::from_secs(3), handshake(&peer)).await??;
    assert_ne!(pex, 0);

    library
        .update_settings(Some(json!({"DisablePEX": true})))
        .await?;
    let mut remaining = Vec::new();
    timeout(Duration::from_secs(3), original.read_to_end(&mut remaining)).await??;
    let retry = library.acquire(&pending.hash).await?;
    assert!(!Arc::ptr_eq(&pending, &retry));
    let (_socket, pex) = timeout(Duration::from_secs(3), handshake(&peer)).await??;
    assert_eq!(pex, 0);
    assert!(Arc::ptr_eq(&retry, &library.acquire(&pending.hash).await?));
    library.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn metadata_offer_replaces_pex_timeout_and_private_metadata_discards_hints() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut args = Args::local(0, dir.path())?;
    args.torrentaddr = Some("127.0.0.1:0".parse()?);
    let engine = Engine::new(Arc::new(args));
    let peer = TcpListener::bind("127.0.0.1:0").await?;
    let info = b"d6:lengthi7e4:name8:Demo.mp412:piece lengthi16384e6:pieces20:123456789012345678907:privatei1ee";
    let mut record = Record::new(Metadata::parse(torrent_envelope(info, &[]))?.hash);
    record.peers.push(peer.local_addr()?);

    let exchange = async {
        let (mut socket, id) = handshake_for(&peer, b"11:ut_metadatai").await?;
        assert_ne!(id, 0);
        extended(&mut socket, 0, b"d1:md6:ut_pexi1eee").await?;
        let hello = format!(
            "d1:md11:ut_metadatai2e6:ut_pexi1ee13:metadata_sizei{}ee",
            info.len(),
        );
        extended(&mut socket, 0, hello.as_bytes()).await?;
        // A slow piece must now be governed by the normal peer timeout.
        tokio::time::sleep(Duration::from_millis(3200)).await;
        let mut data =
            format!("d8:msg_typei1e5:piecei0e10:total_sizei{}ee", info.len()).into_bytes();
        data.extend(info);
        extended(&mut socket, id, &data).await?;
        let mut remaining = Vec::new();
        socket.read_to_end(&mut remaining).await?;
        Ok::<_, anyhow::Error>(())
    };
    let config = settings();
    let (meta, _) = timeout(Duration::from_secs(6), async {
        tokio::try_join!(engine.resolve(&record, &config), exchange)
    })
    .await??;
    assert_eq!(meta.hash, record.hash);
    assert!(meta.private);
    assert!(meta.peers.is_empty());
    engine.stop().await;
    Ok(())
}

#[tokio::test]
async fn metadata_pex_respects_privacy_network_and_peer_settings() -> Result<()> {
    let target = TcpListener::bind("127.0.0.1:0").await?;
    for (offline, disabled, private, local, remote) in [
        (true, false, false, true, true),
        (false, true, false, true, true),
        (false, false, true, true, true),
        (false, false, false, false, true),
        (false, false, false, true, false),
    ] {
        let dir = tempfile::tempdir()?;
        let mut args = Args::local(0, dir.path())?;
        args.torrentaddr = Some("127.0.0.1:0".parse()?);
        args.offline = offline;
        args.allow_local_sources = local;
        let engine = Engine::new(Arc::new(args));
        let relay = TcpListener::bind("127.0.0.1:0").await?;
        let mut record = Record::new("12".repeat(20));
        record.private = private;
        record.peers.push(relay.local_addr()?);
        let config = Settings {
            disable_pex: disabled,
            ..settings()
        };
        let exchange = async {
            let (mut socket, id) = handshake(&relay).await?;
            assert_eq!(id != 0, !offline && !disabled && !private);
            let hello = format!("d1:md6:ut_pexi{}eee", u8::from(remote));
            extended(&mut socket, 0, hello.as_bytes()).await?;
            if id != 0 {
                let mut list = b"d5:added6:".to_vec();
                list.extend(compact(target.local_addr()?));
                list.push(b'e');
                extended(&mut socket, id, &list).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let (result, exchange) = timeout(Duration::from_secs(3), async {
            tokio::join!(engine.resolve(&record, &config), exchange)
        })
        .await?;
        exchange?;
        assert!(result.is_err());
        engine.stop().await;
    }
    assert!(
        timeout(Duration::from_millis(100), target.accept())
            .await
            .is_err()
    );
    Ok(())
}
