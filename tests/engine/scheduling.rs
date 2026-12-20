use std::{sync::Arc, time::Duration};

use anyhow::Result;
use clap::Parser;
use crabserver::{
    config::{Args, Settings},
    engine::{Engine, Live},
    metainfo::{Metadata, Record},
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use super::{
    BLOCK, PIECE, Seeder, block_message, connect, connect_with_window, data, piece_message,
    piece_message_with_length, send_block,
};

struct Swarm {
    _dir: TempDir,
    engine: Engine,
    live: Arc<Live>,
    meta: Metadata,
}

impl Swarm {
    async fn start(peers: &[&TcpListener], slots: usize) -> Result<Self> {
        Self::with_limit(peers, slots, 0).await
    }

    async fn with_limit(peers: &[&TcpListener], slots: usize, kib_per_second: u32) -> Result<Self> {
        let seed = Seeder::new(8 * PIECE).await?;
        Self::with_seed(peers, seed, slots * PIECE, kib_per_second).await
    }

    async fn with_seed(
        peers: &[&TcpListener],
        seed: Seeder,
        cache_size: usize,
        kib_per_second: u32,
    ) -> Result<Self> {
        let meta = Metadata::parse(seed.torrent.clone())?;
        seed.session.stop().await;

        let dir = tempfile::tempdir()?;
        let mut args =
            Args::parse_from(["test", "--offline", "--path", dir.path().to_str().unwrap()]);
        for peer in peers {
            args.peer.push(peer.local_addr()?);
        }
        let engine = Engine::new(Arc::new(args));
        let record = Record::new(meta.hash.clone());
        let settings = Settings {
            cache_size: cache_size as u64,
            reader_read_a_head: 100,
            responsive_mode: false,
            download_rate_limit: kib_per_second,
            ..Default::default()
        };
        let live = engine
            .start(&meta, &record, &settings, CancellationToken::new())
            .await?;
        Ok(Self {
            _dir: dir,
            engine,
            live,
            meta,
        })
    }

    async fn stop(self) {
        self.live.close().await;
        self.engine.stop().await;
        assert_eq!(self.engine.reserved_bytes(), 0);
    }
}

async fn expect_piece(peer: &mut TcpStream, kind: u8, index: usize) -> Result<()> {
    for offset in (0..PIECE).step_by(BLOCK) {
        assert_eq!(block_message(peer, kind).await?, (index, offset));
    }
    Ok(())
}

async fn send_piece(peer: &mut TcpStream, index: usize) -> Result<()> {
    for offset in (0..PIECE).step_by(BLOCK) {
        send_block(peer, index, offset).await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn full_playback_window_keeps_the_seed_for_a_later_seek() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let swarm = Swarm::start(&[&listener], 1).await?;
    let file = swarm.meta.file(1).unwrap();
    let first = swarm.live.reader(file, 0, PIECE as u64).await?;
    let mut peer = connect(&listener, 72, 0xff).await?;
    expect_piece(&mut peer, 6, 0).await?;
    send_piece(&mut peer, 0).await?;

    // A filled window has no requests. The seed must see a keep-alive
    // before its ten-second idle deadline, even when it sends no data.
    timeout(Duration::from_secs(8), async {
        loop {
            let size = peer.read_u32().await? as usize;
            if size == 0 {
                return Ok::<_, anyhow::Error>(());
            }
            assert!(size <= 4096);
            let mut message = vec![0; size];
            peer.read_exact(&mut message).await?;
            assert_ne!(message[0], 6);
        }
    })
    .await??;
    drop(first);
    let mut next = swarm
        .live
        .reader(file, 5 * PIECE as u64, PIECE as u64)
        .await?;
    timeout(Duration::from_secs(2), async {
        expect_piece(&mut peer, 6, 5).await?;
        send_piece(&mut peer, 5).await?;
        let mut bytes = vec![0; PIECE];
        assert_eq!(next.read(&mut bytes).await?, PIECE);
        assert_eq!(bytes, data(5 * PIECE, PIECE));
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    drop(next);
    swarm.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn closed_range_does_not_move_its_end_after_a_read() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let swarm = Swarm::start(&[&listener], 4).await?;
    let file = swarm.meta.file(1).unwrap();
    let start = 113;
    let mut reader = swarm
        .live
        .reader(file, start, 2 * PIECE as u64 - start)
        .await?;

    timeout(Duration::from_secs(5), async {
        let mut peer = connect(&listener, 51, 0xff).await?;
        expect_piece(&mut peer, 6, 0).await?;
        expect_piece(&mut peer, 6, 1).await?;
        send_piece(&mut peer, 0).await?;
        let mut buf = vec![0; PIECE];
        let count = reader.read(&mut buf).await?;
        assert_eq!(count, PIECE - start as usize);
        assert_eq!(&buf[..count], data(start as usize, count));
        // The reader has advanced, but its end still lies exactly at piece 2.
        assert!(
            timeout(Duration::from_millis(150), block_message(&mut peer, 6))
                .await
                .is_err()
        );
        send_piece(&mut peer, 1).await?;
        assert_eq!(reader.read(&mut buf).await?, PIECE);
        assert_eq!(buf, data(PIECE, PIECE));
        assert_eq!(reader.read(&mut buf).await?, 0);
        assert_eq!(swarm.live.cache.filled(), 2 * PIECE as u64);
        Ok::<_, anyhow::Error>(())
    })
    .await??;

    drop(reader);
    swarm.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn seek_frees_one_slot_and_ignores_a_late_reply_on_the_same_connection() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let swarm = Swarm::start(&[&listener], 1).await?;
    let file = swarm.meta.file(1).unwrap();
    let mut stream = swarm
        .live
        .handle
        .clone()
        .stream_with_read_ahead_at(file.engine_index, 0, PIECE as u64)
        .await?;

    timeout(Duration::from_secs(5), async {
        let mut peer = connect_with_window(&listener, 52, 0xff, Some(3)).await?;
        for offset in [0, BLOCK, 2 * BLOCK] {
            assert_eq!(block_message(&mut peer, 6).await?, (0, offset));
        }
        send_block(&mut peer, 0, 0).await?;
        assert_eq!(block_message(&mut peer, 6).await?, (0, 3 * BLOCK));
        stream
            .seek(std::io::SeekFrom::Start((5 * PIECE) as u64))
            .await?;
        for offset in [BLOCK, 2 * BLOCK, 3 * BLOCK] {
            assert_eq!(block_message(&mut peer, 8).await?, (0, offset));
        }
        send_block(&mut peer, 0, BLOCK).await?;
        for offset in (0..PIECE).step_by(BLOCK) {
            assert_eq!(block_message(&mut peer, 6).await?, (5, offset));
            send_block(&mut peer, 5, offset).await?;
        }
        let mut bytes = [0; 128];
        stream.read_exact(&mut bytes).await?;
        assert_eq!(&bytes[..], data(5 * PIECE, bytes.len()));
        assert_eq!(swarm.live.cache.snapshot().0, PIECE as u64);
        assert_eq!(swarm.live.cache.verified_in(0, PIECE as u64), 0);
        Ok::<_, anyhow::Error>(())
    })
    .await??;

    drop(stream);
    swarm.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn cancellation_preserves_blocks_needed_by_a_parked_reader() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let swarm = Swarm::start(&[&listener], 2).await?;
    let file = swarm.meta.file(1).unwrap();
    let playback = swarm.live.reader(file, 0, 2 * PIECE as u64).await?;
    timeout(Duration::from_secs(5), async {
        let mut peer = connect(&listener, 53, 0xff).await?;
        expect_piece(&mut peer, 6, 0).await?;
        expect_piece(&mut peer, 6, 1).await?;
        let mut parked = swarm.live.park(file, PIECE as u64, PIECE as u64).await?;
        drop(playback);
        expect_piece(&mut peer, 8, 0).await?;
        assert_eq!(swarm.live.cache.snapshot().0, PIECE as u64);
        send_piece(&mut peer, 1).await?;
        let mut buf = vec![0; PIECE];
        assert_eq!(parked.read(&mut buf).await?, PIECE);
        assert_eq!(buf, data(PIECE, PIECE));
        assert!(
            timeout(Duration::from_millis(100), block_message(&mut peer, 8))
                .await
                .is_err()
        );
        Ok::<_, anyhow::Error>(())
    })
    .await??;

    swarm.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parked_preload_recovers_stalled_blocks_after_the_first_piece() -> Result<()> {
    let slow = TcpListener::bind("127.0.0.1:0").await?;
    let fast = TcpListener::bind("127.0.0.1:0").await?;
    let swarm = Swarm::start(&[&slow, &fast], 8).await?;
    let file = swarm.meta.file(1).unwrap();
    let piece = PIECE as u64;
    let head = swarm.live.park(file, 0, 3 * piece).await?;
    let tail = swarm.live.park(file, 6 * piece, 2 * piece).await?;

    timeout(Duration::from_secs(4), async {
        // The slow peer holds only the final piece of the index. It stays
        // connected, so a disconnect cannot put its requests back in the queue.
        let mut slow = connect(&slow, 73, 0x01).await?;
        expect_piece(&mut slow, 6, 7).await?;
        let mut fast = connect(&fast, 74, 0xff).await?;
        for _ in 0..4 * PIECE / BLOCK {
            let (index, offset) = block_message(&mut fast, 6).await?;
            assert!(matches!(index, 0..=2 | 6));
            send_block(&mut fast, index, offset).await?;
        }

        // Neither reader advances while the player waits for preload.
        // Sixteen accepted blocks cannot buy a speculative duplicate.
        expect_piece(&mut fast, 6, 7).await?;
        expect_piece(&mut slow, 8, 7).await?;
        send_piece(&mut fast, 7).await?;
        while swarm.live.cache.verified_in(6 * piece, 2 * piece) != 2 * piece {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(swarm.live.cache.verified_in(0, 3 * piece), 3 * piece);
        Ok::<_, anyhow::Error>(())
    })
    .await??;

    drop((head, tail));
    swarm.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn preferred_sources_rank_equal_verified_payloads_by_delivery_speed() -> Result<()> {
    let slow = TcpListener::bind("127.0.0.1:0").await?;
    let fast = TcpListener::bind("127.0.0.1:0").await?;
    let swarm = Swarm::start(&[&slow, &fast], 2).await?;
    let file = swarm.meta.file(1).unwrap();
    let mut reader = swarm.live.reader(file, 0, (2 * PIECE) as u64).await?;

    timeout(Duration::from_secs(5), async {
        // Each peer has a different piece, so there is no duplicate race.
        let mut first = connect(&slow, 78, 0x80).await?;
        expect_piece(&mut first, 6, 0).await?;
        let mut second = connect(&fast, 79, 0x40).await?;
        expect_piece(&mut second, 6, 1).await?;
        send_piece(&mut second, 1).await?;
        tokio::time::sleep(Duration::from_millis(150)).await;
        send_piece(&mut first, 0).await?;

        let mut buf = vec![0; PIECE];
        for index in 0..2 {
            assert_eq!(reader.read(&mut buf).await?, PIECE);
            assert_eq!(buf, data(index * PIECE, PIECE));
        }
        let ranked = swarm.live.handle.live().unwrap().preferred_peers();
        assert_eq!(ranked, [fast.local_addr()?, slow.local_addr()?]);
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    drop(reader);
    swarm.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_budgeted_duplicate_wins_and_the_late_copy_cannot_overwrite_it() -> Result<()> {
    let slow = TcpListener::bind("127.0.0.1:0").await?;
    let fast = TcpListener::bind("127.0.0.1:0").await?;
    let swarm = Swarm::start(&[&slow, &fast], 8).await?;
    let file = swarm.meta.file(1).unwrap();
    let mut reader = swarm.live.reader(file, 0, 6 * PIECE as u64).await?;

    timeout(Duration::from_secs(5), async {
        let mut slow = connect_with_window(&slow, 54, 0x81, Some(4)).await?;
        expect_piece(&mut slow, 6, 0).await?;
        let mut fast = connect(&fast, 55, 0xfc).await?;
        // The slow peer holds the first four blocks. The remaining 20
        // earn credit for exactly one speculative copy.
        for block in 4..24 {
            let (index, offset) = block_message(&mut fast, 6).await?;
            assert_eq!((index, offset), (block / 4, (block % 4) * BLOCK));
            send_block(&mut fast, index, offset).await?;
        }
        assert_eq!(block_message(&mut fast, 6).await?, (0, 0));
        assert!(
            timeout(Duration::from_millis(80), block_message(&mut fast, 6))
                .await
                .is_err()
        );
        send_block(&mut fast, 0, 0).await?;
        assert_eq!(block_message(&mut slow, 8).await?, (0, 0));

        // Deliberately return different bytes after Cancel, before the hash.
        let mut late = piece_message(0, 0);
        late[13] ^= 0xff;
        slow.write_all(&late).await?;
        for offset in [BLOCK, 2 * BLOCK, 3 * BLOCK] {
            send_block(&mut slow, 0, offset).await?;
        }
        let mut buf = vec![0; PIECE];
        assert_eq!(reader.read(&mut buf).await?, PIECE);
        assert_eq!(buf, data(0, PIECE));
        assert_eq!(
            swarm.live.cache.verified_in(0, 6 * PIECE as u64),
            6 * PIECE as u64
        );

        // The slow connection must remain usable for a piece only it has.
        let mut tail = swarm.live.reader(file, 7 * PIECE as u64, 128).await?;
        for offset in (0..PIECE).step_by(BLOCK) {
            assert_eq!(block_message(&mut slow, 6).await?, (7, offset));
            send_block(&mut slow, 7, offset).await?;
        }
        assert_eq!(tail.read(&mut buf).await?, 128);
        assert_eq!(&buf[..128], data(7 * PIECE, 128));
        Ok::<_, anyhow::Error>(())
    })
    .await??;

    drop(reader);
    swarm.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disconnect_requeues_only_missing_blocks_of_a_shared_piece() -> Result<()> {
    let first = TcpListener::bind("127.0.0.1:0").await?;
    let second = TcpListener::bind("127.0.0.1:0").await?;
    let swarm = Swarm::start(&[&first, &second], 1).await?;
    let file = swarm.meta.file(1).unwrap();
    let mut reader = swarm.live.reader(file, 0, PIECE as u64).await?;

    timeout(Duration::from_secs(5), async {
        let mut first = connect_with_window(&first, 56, 0x80, Some(2)).await?;
        assert_eq!(block_message(&mut first, 6).await?, (0, 0));
        assert_eq!(block_message(&mut first, 6).await?, (0, BLOCK));
        let mut second = connect(&second, 57, 0x80).await?;
        assert_eq!(block_message(&mut second, 6).await?, (0, 2 * BLOCK));
        assert_eq!(block_message(&mut second, 6).await?, (0, 3 * BLOCK));
        send_block(&mut first, 0, 0).await?;
        drop(first);
        assert_eq!(block_message(&mut second, 6).await?, (0, BLOCK));
        for offset in [BLOCK, 2 * BLOCK, 3 * BLOCK] {
            send_block(&mut second, 0, offset).await?;
        }
        let mut buf = vec![0; PIECE];
        assert_eq!(reader.read(&mut buf).await?, PIECE);
        assert_eq!(buf, data(0, PIECE));
        Ok::<_, anyhow::Error>(())
    })
    .await??;

    drop(reader);
    swarm.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bad_shared_hash_retries_without_blame_on_the_last_sender() -> Result<()> {
    let bad = TcpListener::bind("127.0.0.1:0").await?;
    let good = TcpListener::bind("127.0.0.1:0").await?;
    let swarm = Swarm::start(&[&bad, &good], 1).await?;
    let file = swarm.meta.file(1).unwrap();
    let mut reader = swarm.live.reader(file, 0, PIECE as u64).await?;

    timeout(Duration::from_secs(5), async {
        let mut bad = connect_with_window(&bad, 58, 0x80, Some(2)).await?;
        assert_eq!(block_message(&mut bad, 6).await?, (0, 0));
        assert_eq!(block_message(&mut bad, 6).await?, (0, BLOCK));
        let mut good = connect(&good, 59, 0x80).await?;
        assert_eq!(block_message(&mut good, 6).await?, (0, 2 * BLOCK));
        assert_eq!(block_message(&mut good, 6).await?, (0, 3 * BLOCK));

        let mut corrupt = piece_message(0, 0);
        corrupt[13] ^= 0xff;
        bad.write_all(&corrupt).await?;
        // Choke after supplying corrupt data, leaving one request to reassign.
        bad.write_all(&[0, 0, 0, 1, 0]).await?;
        assert_eq!(block_message(&mut bad, 8).await?, (0, BLOCK));
        assert_eq!(block_message(&mut good, 6).await?, (0, BLOCK));
        for offset in [BLOCK, 2 * BLOCK, 3 * BLOCK] {
            send_block(&mut good, 0, offset).await?;
        }

        // A bad hash must discard the whole piece. The good peer can still
        // supply the retry, even though it sent the last block of the failure.
        expect_piece(&mut good, 6, 0).await?;
        assert_eq!(swarm.live.cache.verified_in(0, PIECE as u64), 0);
        send_piece(&mut good, 0).await?;
        let mut buf = vec![0; PIECE];
        assert_eq!(reader.read(&mut buf).await?, PIECE);
        assert_eq!(buf, data(0, PIECE));
        Ok::<_, anyhow::Error>(())
    })
    .await??;

    drop(reader);
    swarm.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn slow_single_source_retry_does_not_block_verified_lookahead() -> Result<()> {
    let switched = retry_with_fast_peer_after(0).await?;
    assert!(switched);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn isolated_retry_keeps_progress_beyond_the_duplicate_budget() -> Result<()> {
    // Two pieces of 64 blocks and this prefix earn credit for only six
    // duplicate blocks, even when the faster peer is ready to help.
    let switched = retry_with_fast_peer_after(8).await?;
    assert!(!switched);
    Ok(())
}

async fn retry_with_fast_peer_after(prefix_blocks: usize) -> Result<bool> {
    const SIZE: usize = 1024 * 1024;
    let bad = TcpListener::bind("127.0.0.1:0").await?;
    let slow = TcpListener::bind("127.0.0.1:0").await?;
    let fast = TcpListener::bind("127.0.0.1:0").await?;
    let seed =
        Seeder::with_piece_length(vec![("movie.mp4", data(0, 2 * SIZE))], SIZE as u32).await?;
    let swarm = Swarm::with_seed(&[&bad, &slow, &fast], seed, 2 * SIZE, 0).await?;
    let mut reader = swarm
        .live
        .reader(swarm.meta.file(1).unwrap(), 0, (2 * SIZE) as u64)
        .await?;

    let switched = timeout(Duration::from_secs(5), async {
        // A bad block from one of two peers requires an isolated retry.
        let mut bad = connect_with_window(&bad, 75, 0x80, Some(2)).await?;
        assert_eq!(block_message(&mut bad, 6).await?, (0, 0));
        assert_eq!(block_message(&mut bad, 6).await?, (0, BLOCK));
        let mut slow = connect_with_window(&slow, 76, 0x80, Some(1)).await?;
        assert_eq!(block_message(&mut slow, 6).await?, (0, 2 * BLOCK));
        let mut corrupt = piece_message(0, 0);
        corrupt[13] ^= 0xff;
        corrupt.extend_from_slice(&[0, 0, 0, 1, 0]);
        bad.write_all(&corrupt).await?;
        send_block(&mut slow, 0, 2 * BLOCK).await?;
        for _ in 2..SIZE / BLOCK {
            let (index, offset) = block_message(&mut slow, 6).await?;
            assert_eq!(index, 0);
            send_block(&mut slow, index, offset).await?;
        }
        assert_eq!(block_message(&mut slow, 6).await?, (0, 0));
        for block in 0..prefix_blocks {
            send_block(&mut slow, 0, block * BLOCK).await?;
            assert_eq!(block_message(&mut slow, 6).await?, (0, (block + 1) * BLOCK));
        }

        // Every reply beats the block timeout. Keep that pace for long
        // enough to allow a handoff, then finish the control run quickly.
        let mut fast = connect(&fast, 77, 0xc0).await?;
        let trickle = async {
            for block in prefix_blocks..SIZE / BLOCK {
                if block < prefix_blocks + 8 {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
                send_block(&mut slow, 0, block * BLOCK).await?;
                if block + 1 < SIZE / BLOCK {
                    assert_eq!(block_message(&mut slow, 6).await?, (0, (block + 1) * BLOCK));
                }
            }
            Ok::<_, anyhow::Error>(false)
        };
        let recover = async {
            for offset in (0..SIZE).step_by(BLOCK) {
                assert_eq!(block_message(&mut fast, 6).await?, (1, offset));
                fast.write_all(&piece_message_with_length(1, offset, SIZE))
                    .await?;
            }
            // Restart from byte zero so that the retry still has a single source.
            for offset in (0..SIZE).step_by(BLOCK) {
                assert_eq!(block_message(&mut fast, 6).await?, (0, offset));
                send_block(&mut fast, 0, offset).await?;
            }
            Ok::<_, anyhow::Error>(true)
        };
        let switched = tokio::select! {
            result = trickle => result,
            result = recover => result,
        }?;
        let mut buf = vec![0; BLOCK];
        assert_eq!(reader.read(&mut buf).await?, BLOCK);
        assert_eq!(buf, data(0, BLOCK));
        assert_eq!(
            swarm.live.cache.verified_in(0, (2 * SIZE) as u64),
            (2 * SIZE) as u64
        );
        Ok::<_, anyhow::Error>(switched)
    })
    .await??;
    drop(reader);
    swarm.stop().await;
    Ok(switched)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn waiting_for_rate_limit_does_not_send_a_stale_request() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let swarm = Swarm::with_limit(&[&listener], 1, 16).await?;
    let file = swarm.meta.file(1).unwrap();
    let reader = swarm.live.reader(file, 0, PIECE as u64).await?;

    timeout(Duration::from_secs(5), async {
        let mut peer = connect(&listener, 60, 0xff).await?;
        // The entire burst is spent on the initial 16 KiB block.
        assert_eq!(block_message(&mut peer, 6).await?, (0, 0));
        assert!(
            timeout(Duration::from_millis(100), block_message(&mut peer, 6))
                .await
                .is_err()
        );
        drop(reader);
        let next = swarm.live.reader(file, 3 * PIECE as u64, 128).await?;
        assert_eq!(block_message(&mut peer, 8).await?, (0, 0));
        assert_eq!(block_message(&mut peer, 6).await?, (3, 0));
        drop(next);
        assert_eq!(block_message(&mut peer, 8).await?, (3, 0));
        assert_eq!(swarm.live.cache.snapshot().0, 0);
        Ok::<_, anyhow::Error>(())
    })
    .await??;

    swarm.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stalled_lookahead_makes_room_for_another_readers_index() -> Result<()> {
    let video = TcpListener::bind("127.0.0.1:0").await?;
    let index = TcpListener::bind("127.0.0.1:0").await?;
    let swarm = Swarm::start(&[&video, &index], 2).await?;
    let file = swarm.meta.file(1).unwrap();
    let mut playback = swarm.live.reader(file, 0, file.length).await?;

    timeout(Duration::from_secs(5), async {
        let mut video = connect(&video, 61, 0xc0).await?;
        expect_piece(&mut video, 6, 0).await?;
        expect_piece(&mut video, 6, 1).await?;
        let mut index = connect(&index, 62, 0x01).await?;
        let mut tail = swarm.live.reader(file, 7 * PIECE as u64, 128).await?;
        // Both slots are in flight. Only the second piece is speculative.
        expect_piece(&mut video, 8, 1).await?;
        expect_piece(&mut index, 6, 7).await?;
        send_piece(&mut index, 7).await?;
        let mut buf = [0; 128];
        assert_eq!(tail.read(&mut buf).await?, buf.len());
        assert_eq!(&buf[..], data(7 * PIECE, buf.len()));

        send_piece(&mut video, 0).await?;
        assert_eq!(playback.read(&mut buf).await?, buf.len());
        assert_eq!(&buf[..], data(0, buf.len()));
        assert!(swarm.live.cache.snapshot().0 <= 2 * PIECE as u64);
        Ok::<_, anyhow::Error>(())
    })
    .await??;

    drop(playback);
    swarm.stop().await;
    Ok(())
}
