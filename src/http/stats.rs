//! Passive diagnostics for the web panel. Unlike a player buffer request,
//! inspecting a torrent must never start it or refresh its idle timer.

use axum::{
    Json,
    response::{IntoResponse, Response},
};
use serde::Serialize;

use super::{ApiError, App, Result};
use crate::engine::{Live, PieceMap};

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
