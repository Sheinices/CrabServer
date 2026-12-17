use std::{sync::Arc, time::Duration};

use anyhow::Result;
use clap::Parser;
use crabserver::{
    config::{Args, MIB, Settings},
    engine::Engine,
    metainfo::{Metadata, Record},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;

use super::common::{Seeder, data};

const PIECE: usize = 64 * 1024;
const BLOCK: usize = 16 * 1024;

async fn connect(listener: &TcpListener, id: u8, pieces: u8) -> Result<TcpStream> {
    let (mut stream, _) = listener.accept().await?;
    let mut handshake = [0; 68];
    stream.read_exact(&mut handshake).await?;
    assert_eq!(&handshake[1..20], b"BitTorrent protocol");
    handshake[20..28].fill(0);
    handshake[48..].fill(id);
    stream.write_all(&handshake).await?;
    // Bitfield followed by Unchoke.
    stream
        .write_all(&[0, 0, 0, 2, 5, pieces, 0, 0, 0, 1, 1])
        .await?;
    Ok(stream)
}

async fn block_message(stream: &mut TcpStream, kind: u8) -> Result<(usize, usize)> {
    loop {
        let length = stream.read_u32().await? as usize;
        assert!(length <= 4096);
        let mut bytes = vec![0; length];
        stream.read_exact(&mut bytes).await?;
        if bytes.first() != Some(&kind) {
            continue;
        }
        assert_eq!(length, 13);
        let index = u32::from_be_bytes(bytes[1..5].try_into()?) as usize;
        let offset = u32::from_be_bytes(bytes[5..9].try_into()?) as usize;
        assert_eq!(u32::from_be_bytes(bytes[9..].try_into()?) as usize, BLOCK);
        return Ok((index, offset));
    }
}

async fn send_block(stream: &mut TcpStream, index: usize, offset: usize) -> Result<()> {
    let mut message = Vec::with_capacity(BLOCK + 13);
    message.extend_from_slice(&((BLOCK + 9) as u32).to_be_bytes());
    message.push(7);
    message.extend_from_slice(&(index as u32).to_be_bytes());
    message.extend_from_slice(&(offset as u32).to_be_bytes());
    message.extend_from_slice(&data(index * PIECE + offset, BLOCK));
    stream.write_all(&message).await?;
    Ok(())
}

async fn request_head(stream: &mut TcpStream) -> Result<()> {
    stream.write_u32(13).await?;
    stream.write_u8(6).await?;
    stream.write_u32(0).await?;
    stream.write_u32(0).await?;
    stream.write_u32(BLOCK as u32).await?;
    Ok(())
}

async fn receive(stream: &mut TcpStream, kind: u8) -> Result<Vec<u8>> {
    loop {
        let length = stream.read_u32().await? as usize;
        assert!(length <= BLOCK + 9);
        let mut bytes = vec![0; length];
        stream.read_exact(&mut bytes).await?;
        if bytes.first() == Some(&kind) {
            return Ok(bytes);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn responsive_reads_wait_for_the_right_block_and_skip_no_gaps() -> Result<()> {
    let seed = Seeder::new(2 * PIECE).await?;
    let meta = Metadata::parse(seed.torrent.clone())?;
    seed.session.stop().await;
    let dir = tempfile::tempdir()?;
    let peer = TcpListener::bind("127.0.0.1:0").await?;
    let args = Args::parse_from([
        "test",
        "--offline",
        "--path",
        dir.path().to_str().unwrap(),
        "--peer",
        &peer.local_addr()?.to_string(),
    ]);
    let engine = Engine::new(Arc::new(args));
    let settings = Settings {
        cache_size: PIECE as u64,
        responsive_mode: true,
        ..Default::default()
    };
    let record = Record::new(meta.hash.clone());
    let live = engine
        .start(&meta, &record, &settings, CancellationToken::new())
        .await?;
    let file = meta.file(1).unwrap();
    let mut quick = live.reader(file, 15, (PIECE - 15) as u64).await?;
    let mut verified = live
        .handle
        .clone()
        .stream_with_read_ahead_at(file.engine_index, 0, 32)
        .await?;
    timeout(Duration::from_secs(5), async {
        let mut source = connect(&peer, 39, 0x80).await?;
        for offset in (0..PIECE).step_by(BLOCK) {
            assert_eq!(block_message(&mut source, 6).await?, (0, offset));
        }
        let mut buf = vec![0; PIECE];
        send_block(&mut source, 0, BLOCK * 2).await?;
        let short = Duration::from_millis(80);
        assert!(timeout(short, quick.read(&mut buf)).await.is_err());
        send_block(&mut source, 0, 0).await?;
        let count = quick.read(&mut buf).await?;
        assert_eq!(count, BLOCK - 15);
        assert_eq!(&buf[..count], data(15, count));
        assert!(timeout(short, quick.read(&mut buf)).await.is_err());
        assert!(timeout(short, verified.read(&mut buf)).await.is_err());
        assert_eq!(live.cache.verified_in(0, PIECE as u64), 0);
        send_block(&mut source, 0, BLOCK).await?;
        let count = quick.read(&mut buf).await?;
        assert_eq!(count, 2 * BLOCK);
        assert_eq!(&buf[..count], data(BLOCK, count));
        send_block(&mut source, 0, BLOCK * 3).await?;
        verified.read_exact(&mut buf).await?;
        assert_eq!(buf, data(0, PIECE));
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    drop(verified);
    drop(quick);
    live.close().await;
    engine.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn upload_defaults_to_verified_pieces_and_respects_opt_out() -> Result<()> {
    let seed = Seeder::new(4 * PIECE).await?;
    let meta = Metadata::parse(seed.torrent.clone())?;
    let file = meta.file(1).unwrap();
    let dir = tempfile::tempdir()?;
    for enabled in [true, false] {
        let peer = TcpListener::bind("127.0.0.1:0").await?;
        let args = Args::parse_from([
            "test",
            "--offline",
            "--path",
            dir.path().to_str().unwrap(),
            "--peer",
            &peer.local_addr()?.to_string(),
            "--peer",
            &seed.addr.to_string(),
        ]);
        let engine = Engine::new(Arc::new(args));
        let mut settings = Settings {
            cache_size: PIECE as u64,
            upload_rate_limit: 64,
            ..Default::default()
        };
        if !enabled {
            settings.disable_upload = true;
        }
        let record = Record::new(meta.hash.clone());
        let live = engine
            .start(&meta, &record, &settings, CancellationToken::new())
            .await?;
        timeout(Duration::from_secs(5), async {
            let mut receiver = connect(&peer, 33, 0).await?;
            receiver.write_all(&[0, 0, 0, 1, 2]).await?;
            let mut bytes = [0; 32];
            let mut reader = live.reader(file, 0, 32).await?;
            reader.read(&mut bytes).await?;
            drop(reader);
            if enabled {
                assert_eq!(receive(&mut receiver, 4).await?, [4, 0, 0, 0, 0]);
                request_head(&mut receiver).await?;
                let part = receive(&mut receiver, 7).await?;
                assert_eq!(part[1..9], [0; 8]);
                assert_eq!(&part[9..], data(0, BLOCK));

                // Replace the single cache slot, then request the old index.
                let mut next = live.reader(file, PIECE as u64, 32).await?;
                next.read(&mut bytes).await?;
                assert_eq!(live.cache.verified_in(0, PIECE as u64), 0);
                assert_eq!(receive(&mut receiver, 4).await?, [4, 0, 0, 0, 1]);
            }
            request_head(&mut receiver).await?;
            assert!(receive(&mut receiver, 7).await.is_err());
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        live.close().await;
        engine.stop().await;
        assert_eq!(engine.reserved_bytes(), 0);
    }
    seed.session.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn faster_peer_finishes_only_missing_blocks_of_stalled_piece() -> Result<()> {
    let seed = Seeder::new(2 * PIECE).await?;
    let meta = Metadata::parse(seed.torrent.clone())?;
    seed.session.stop().await;
    let dir = tempfile::tempdir()?;
    let slow = TcpListener::bind("127.0.0.1:0").await?;
    let fast = TcpListener::bind("127.0.0.1:0").await?;
    let args = Args::parse_from([
        "test",
        "--offline",
        "--path",
        dir.path().to_str().unwrap(),
        "--peer",
        &slow.local_addr()?.to_string(),
        "--peer",
        &fast.local_addr()?.to_string(),
    ]);
    let engine = Engine::new(Arc::new(args));
    let settings = Settings {
        cache_size: MIB,
        ..Default::default()
    };
    let record = Record::new(meta.hash.clone());
    let live = engine
        .start(&meta, &record, &settings, CancellationToken::new())
        .await?;
    let file = meta.file(1).unwrap();
    let mut reader = live.reader(file, 0, file.length).await?;
    timeout(Duration::from_secs(5), async {
        let mut slow = connect(&slow, 42, 0x80).await?;
        assert_eq!(block_message(&mut slow, 6).await?, (0, 0));
        send_block(&mut slow, 0, 0).await?;

        let mut fast = connect(&fast, 43, 0xc0).await?;
        for offset in (0..PIECE).step_by(BLOCK) {
            assert_eq!(block_message(&mut fast, 6).await?, (1, offset));
            sleep(Duration::from_millis(5)).await;
            send_block(&mut fast, 1, offset).await?;
        }
        // Keep the slow connection open. No disconnect or failed hash
        // should be needed to make progress on the first piece.
        let (cancelled, _) = block_message(&mut slow, 8).await?;
        assert_eq!(cancelled, 0);
        for offset in (BLOCK..PIECE).step_by(BLOCK) {
            assert_eq!(block_message(&mut fast, 6).await?, (0, offset));
            send_block(&mut fast, 0, offset).await?;
        }
        let mut bytes = [0; 4096];
        let count = reader.read(&mut bytes).await?;
        assert!(count > 0);
        assert_eq!(&bytes[..count], data(0, count));
        assert_eq!(live.cache.filled(), 2 * PIECE as u64);
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    drop(reader);
    live.close().await;
    engine.stop().await;
    assert_eq!(engine.reserved_bytes(), 0);
    Ok(())
}
