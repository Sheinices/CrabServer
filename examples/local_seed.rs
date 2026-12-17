//! Seed a local test fixture on loopback. Used to measure a separate CrabServer process.

use std::{net::Ipv4Addr, path::PathBuf};

use anyhow::{Context, Result, ensure};
use clap::Parser;
use librqbit::{
    AddTorrent, AddTorrentOptions, CreateTorrentOptions, ListenerMode, ListenerOptions, Session,
    SessionOptions, create_torrent, spawn_utils::BlockingSpawner,
};
use serde_json::json;

#[derive(Parser)]
struct Args {
    /// File or directory to serve for the duration of this process.
    source: PathBuf,
    /// Optional path to write .torrent metadata.
    #[arg(long)]
    torrent: Option<PathBuf>,
    /// Piece size in KiB.
    #[arg(long, default_value_t = 256, value_parser = clap::value_parser!(u32).range(16..=16384))]
    piece_kib: u32,
}

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<()> {
    let args = Args::parse();
    let path = args.source.canonicalize()?;
    let dir = path.parent().context("missing parent directory")?;
    let torrent = create_torrent(
        &path,
        CreateTorrentOptions {
            piece_length: Some(args.piece_kib * 1024),
            ..Default::default()
        },
        &BlockingSpawner::new(1),
    )
    .await?
    .as_bytes()?;
    if let Some(output) = args.torrent {
        use std::io::Write;
        std::fs::File::create_new(output)?.write_all(&torrent)?;
    }
    let session = Session::new_with_opts(
        dir.to_owned(),
        SessionOptions {
            dht: None,
            disable_trackers: true,
            disable_local_service_discovery: true,
            listen: Some(ListenerOptions {
                listen_addr: (Ipv4Addr::LOCALHOST, 0).into(),
                mode: ListenerMode::TcpOnly,
                ipv4_only: true,
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .await?;
    let peer = session.listen_addr().context("not listening")?;
    let handle = session
        .add_torrent(
            AddTorrent::from_bytes(torrent),
            Some(AddTorrentOptions {
                overwrite: true,
                output_folder: path.is_dir().then(|| path.display().to_string()),
                ..Default::default()
            }),
        )
        .await?
        .into_handle()
        .context("torrent not started")?;
    handle.wait_until_initialized().await?;
    let stats = handle.stats();
    ensure!(
        stats.progress_bytes == stats.total_bytes,
        "seed verification failed"
    );
    let hash = handle.info_hash().as_string();
    println!(
        "{}",
        json!({
            "peer": peer,
            "hash": hash,
            "magnet": format!("magnet:?xt=urn:btih:{hash}"),
            "bytes": stats.total_bytes
        })
    );
    tokio::signal::ctrl_c().await?;
    session.stop().await;
    Ok(())
}
