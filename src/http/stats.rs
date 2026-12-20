//! Passive diagnostics for the web panel. Unlike a player buffer request,
//! inspecting a torrent must never start it or refresh its idle timer.

use axum::{
    Json,
    response::{IntoResponse, Response},
};
use serde::Serialize;
use serde_json::json;

use super::{ApiError, App, Result};
use crate::engine::{Live, PieceMap};

/// A TV only needs one file's verified ranges, never a copy of every path,
/// tracker, poster and piece in the torrent. Polling must not keep it alive.
pub(super) fn playback(app: &App, hash: &str, index: usize) -> Result<Response> {
    let active = app.library.active(hash).ok_or_else(ApiError::missing)?;
    let Some(live) = active.live() else {
        return Ok(Json(json!({})).into_response());
    };
    let status = app.library.status(hash).ok_or_else(ApiError::missing)?;
    let file = status
        .file_stats
        .as_ref()
        .and_then(|files| files.iter().find(|file| file.id == index))
        .ok_or_else(ApiError::missing)?;
    let (ranges, truncated) = live.cache.file_ranges(file.offset, file.length);
    let mut readers = live.readers().into_iter().filter(|reader| {
        !reader.background && (file.offset..file.offset + file.length).contains(&reader.position)
    });
    // Two devices or a thumbnail probe can be reading different positions.
    // Do not attribute one reader's contiguous reserve to another.
    let ahead = match (readers.next(), readers.next()) {
        (Some(reader), None) => Some(live.cache.buffered_ahead(
            reader.position,
            reader.window_end.min(file.offset + file.length),
        )),
        _ => None,
    };
    Ok(Json(json!({
        "Server": crate::VERSION,
        "Hash": hash,
        "FileId": file.id,
        "FileLength": file.length,
        "Capacity": live.cache.capacity,
        "Filled": live.cache.filled(),
        "Verified": status.transfer.loaded_size,
        "Ahead": ahead,
        "Ranges": ranges,
        "Truncated": truncated,
        "Torrent": status.transfer,
    }))
    .into_response())
}

#[derive(Serialize)]
struct Position {
    offset: u64,
    buffered: u64,
    first_piece: u64,
    end_piece: u64,
    preload: bool,
}

#[derive(Serialize)]
struct Peer {
    address: String,
    client: Option<String>,
    transport: Option<String>,
    received: u64,
    sent: u64,
    checked: u32,
}

#[derive(Serialize)]
struct Snapshot {
    cache: Option<PieceMap>,
    readers: Vec<Position>,
    #[serde(skip_serializing_if = "Option::is_none")]
    peers: Option<Vec<Peer>>,
}

fn connections(live: &Live) -> Vec<Peer> {
    let Some(state) = live.handle.live() else {
        return Vec::new();
    };
    let snapshot = state.per_peer_stats_snapshot(Default::default());
    let mut peers: Vec<_> = snapshot
        .peers
        .into_iter()
        .map(|(address, stats)| Peer {
            address,
            client: stats
                .client_name
                .map(|name| name.chars().take(80).collect()),
            transport: stats.conn_kind.map(|kind| kind.to_string()),
            received: stats.counters.fetched_bytes,
            sent: stats.counters.uploaded_bytes,
            checked: stats.counters.downloaded_and_checked_pieces,
        })
        .collect();
    peers.sort_unstable_by(|a, b| {
        b.received
            .cmp(&a.received)
            .then_with(|| a.address.cmp(&b.address))
    });
    peers
}

pub(super) fn snapshot(app: &App, hash: &str, with_peers: bool) -> Result<Response> {
    if !app.library.contains(hash) {
        return Err(ApiError::missing());
    }
    let live = app.library.active(hash).and_then(|active| active.live());
    let mut result = Snapshot {
        cache: None,
        readers: Vec::new(),
        peers: with_peers.then(Vec::new),
    };
    if let Some(live) = live {
        result.cache = Some(live.cache.piece_map());
        result.readers = live
            .readers()
            .into_iter()
            .map(|reader| Position {
                offset: reader.position,
                buffered: live
                    .cache
                    .buffered_ahead(reader.position, reader.window_end),
                first_piece: reader.reader,
                end_piece: reader.end,
                preload: reader.background,
            })
            .collect();
        if with_peers {
            result.peers = Some(connections(&live));
        }
    }
    Ok(Json(result).into_response())
}
