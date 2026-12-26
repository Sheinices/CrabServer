use std::sync::Arc;

use serde::Serialize;

use super::Entry;
use crate::metainfo::{File, Labels};

#[derive(Debug, Clone, Serialize)]
pub struct Status {
    #[serde(flatten)]
    pub labels: Labels,
    pub category_auto: bool,
    pub hash: String,
    pub name: String,
    pub timestamp: u64,
    pub torrent_size: u64,
    #[cfg(feature = "router-lite")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub piece_length: Option<u64>,
    pub stat: u8,
    pub stat_string: &'static str,
    pub saved: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub torrs_hash: Option<Arc<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_stats: Option<Arc<[File]>>,
    #[serde(flatten)]
    pub transfer: Transfer,
}

impl Status {
    pub fn in_database(&self) -> bool {
        self.stat == 5
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Transfer {
    pub loaded_size: u64,
    pub preloaded_bytes: u64,
    pub preload_size: u64,
    pub download_speed: u64,
    pub upload_speed: u64,
    pub total_peers: u32,
    pub pending_peers: u32,
    pub active_peers: u32,
    pub connected_seeders: u32,
    pub half_open_peers: u32,
    pub bytes_written: u64,
    pub bytes_written_data: u64,
    pub bytes_read: u64,
    pub bytes_read_data: u64,
    pub bytes_read_useful_data: u64,
    pub pieces_dirtied_good: u64,
}

impl Entry {
    pub(super) fn status(&self) -> Status {
        let mut transfer = Transfer::default();
        let mut error = None;
        let mut file_stats = None;
        let (stat, stat_string) = if let Some(active) = &self.active {
            let preloading = {
                let preload = active.preload.lock();
                transfer.preloaded_bytes = preload.loaded;
                transfer.preload_size = preload.target;
                preload.busy
            };
            if let Some(live) = active.live.read().as_ref() {
                let stats = live.handle.stats();
                error = stats.error;
                if let Some(info) = stats.live {
                    let snap = info.snapshot;
                    transfer.loaded_size = live.cache.verified_in(0, self.record.torrent_size);
                    transfer.download_speed = info.download_speed.as_bytes();
                    transfer.upload_speed = info.upload_speed.as_bytes();
                    transfer.total_peers = snap.peer_stats.seen;
                    transfer.pending_peers = snap.peer_stats.queued;
                    transfer.active_peers = snap.peer_stats.live;
                    transfer.connected_seeders = snap.peer_stats.live_seeders;
                    transfer.half_open_peers = snap.peer_stats.connecting;
                    transfer.bytes_read = snap.fetched_bytes;
                    transfer.bytes_read_data = snap.fetched_bytes;
                    transfer.bytes_read_useful_data = snap.downloaded_and_checked_bytes;
                    transfer.pieces_dirtied_good = snap.downloaded_and_checked_pieces;
                    transfer.bytes_written = snap.uploaded_bytes;
                    transfer.bytes_written_data = snap.uploaded_bytes;
                }
            }
            match active.metadata.get() {
                Some(Ok(meta)) => {
                    // bytes_read includes the info dictionary received from peers.
                    // The local torrent envelope, cache and media counters are separate.
                    if active.metadata_from_peers {
                        transfer.bytes_read = transfer
                            .bytes_read
                            .saturating_add(meta.info_bytes().len() as u64);
                    }
                    file_stats = Some(meta.files.clone());
                    if preloading {
                        (2, "Torrent preload")
                    } else {
                        (3, "Torrent working")
                    }
                }
                Some(Err(message)) => {
                    error = Some(message.clone());
                    (4, "Torrent closed")
                }
                None => (1, "Torrent getting info"),
            }
        } else {
            (5, "Torrent in db")
        };
        let mut labels = self.record.labels.clone();
        self.category().clone_into(&mut labels.category);
        Status {
            labels,
            category_auto: self.inferred_category.is_some(),
            hash: self.record.hash.clone(),
            name: self.record.name.clone(),
            timestamp: self.record.timestamp,
            torrent_size: self.record.torrent_size,
            #[cfg(feature = "router-lite")]
            piece_length: self
                .active
                .as_ref()
                .and_then(|active| active.metadata.get())
                .and_then(|result| result.as_ref().ok())
                .map(|meta| meta.piece_length),
            stat,
            stat_string,
            saved: self.saved,
            torrs_hash: self.token(),
            error,
            file_stats,
            transfer,
        }
    }
}
