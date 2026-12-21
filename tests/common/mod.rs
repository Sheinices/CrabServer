use std::{net::SocketAddr, sync::Arc};

use anyhow::Result;
use bytes::Bytes;
use librqbit::{
    AddTorrent, AddTorrentOptions, CreateTorrentOptions, ListenerMode, ListenerOptions, Session,
    SessionOptions, create_torrent, spawn_utils::BlockingSpawner,
};
use tempfile::TempDir;

pub struct Seeder {
    pub session: Arc<Session>,
    pub torrent: Bytes,
    pub addr: SocketAddr,
    _dir: TempDir,
}

pub fn data(offset: usize, len: usize) -> Vec<u8> {
    (offset..offset + len)
        .map(|p| ((p ^ (p >> 9) ^ (p >> 17)) % 251) as u8)
        .collect()
}

impl Seeder {
    pub async fn new(bytes: usize) -> Result<Self> {
        Self::serve(data(0, bytes)).await
    }

    pub async fn serve(contents: Vec<u8>) -> Result<Self> {
        Self::from_files(vec![("Demo.mp4", contents)]).await
    }

    pub async fn from_files(files: Vec<(&str, Vec<u8>)>) -> Result<Self> {
        Self::with_piece_length(files, 64 * 1024).await
    }

    pub async fn with_piece_length(files: Vec<(&str, Vec<u8>)>, piece_length: u32) -> Result<Self> {
        Self::with_protocol(files, piece_length, false).await
    }

    pub async fn with_protocol(
        files: Vec<(&str, Vec<u8>)>,
        piece_length: u32,
        force_encryption: bool,
    ) -> Result<Self> {
        Self::with_transport(files, piece_length, force_encryption, ListenerMode::TcpOnly).await
    }

    pub async fn with_transport(
        files: Vec<(&str, Vec<u8>)>,
        piece_length: u32,
        force_encryption: bool,
        mode: ListenerMode,
    ) -> Result<Self> {
        let bytes: usize = files.iter().map(|(_, data)| data.len()).sum();
        let dir = tempfile::tempdir()?;
        let root = if files.len() > 1 {
            dir.path().join("Demo")
        } else {
            dir.path().to_owned()
        };
        let path = if files.len() > 1 {
            root.clone()
        } else {
            root.join(files[0].0)
        };
        for (name, data) in files {
            let file = root.join(name);
            tokio::fs::create_dir_all(file.parent().unwrap()).await?;
            tokio::fs::write(file, data).await?;
        }
        let torrent = create_torrent(
            &path,
            CreateTorrentOptions {
                piece_length: Some(piece_length),
                ..Default::default()
            },
            &BlockingSpawner::new(1),
        )
        .await?
        .as_bytes()?;
        let session = Session::new_with_opts(
            dir.path().to_owned(),
            SessionOptions {
                dht: None,
                force_encryption,
                disable_trackers: true,
                disable_local_service_discovery: true,
                listen: Some(ListenerOptions {
                    mode,
                    listen_addr: ([127, 0, 0, 1], 0).into(),
                    ipv4_only: true,
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await?;
        let addr = session.listen_addr().unwrap();
        let handle = session
            .add_torrent(
                AddTorrent::from_bytes(torrent.clone()),
                Some(AddTorrentOptions {
                    overwrite: true,
                    output_folder: Some(root.display().to_string()),
                    ..Default::default()
                }),
            )
            .await?
            .into_handle()
            .unwrap();
        handle.wait_until_initialized().await?;
        assert_eq!(handle.stats().progress_bytes, bytes as u64);
        Ok(Self {
            session,
            torrent,
            addr,
            _dir: dir,
        })
    }
}
