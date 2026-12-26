// Modified by CrabServer. See PATCH.md for bounded metadata peer discovery.
use std::{
    collections::HashSet,
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use anyhow::Context;
use buffers::ByteBufOwned;
use futures::{Stream, StreamExt, stream::FuturesUnordered};
use librqbit_core::torrent_metainfo::TorrentMetaV1Info;
use tracing::{Instrument, debug, debug_span};

use crate::{
    peer_connection::PeerConnectionOptions, peer_info_reader, spawn_utils::BlockingSpawner,
    stream_connect::StreamConnector,
};
use librqbit_core::hash_id::Id20;

#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum ReadMetainfoResult<Rx> {
    Found {
        source: SocketAddr,
        info: TorrentMetaV1Info<ByteBufOwned>,
        info_bytes: ByteBufOwned,
        rx: Rx,
        seen: HashSet<SocketAddr>,
    },
    ChannelClosed {
        #[allow(dead_code)]
        seen: HashSet<SocketAddr>,
    },
}

pub async fn read_metainfo_from_peer_receiver<A: Stream<Item = SocketAddr> + Unpin>(
    peer_id: Id20,
    info_hash: Id20,
    initial_addrs: Vec<SocketAddr>,
    addrs_stream: A,
    peer_connection_options: Option<PeerConnectionOptions>,
    connector: Arc<StreamConnector>,
    client_name_and_version: String,
    pex_filter: Option<fn(IpAddr) -> bool>,
) -> ReadMetainfoResult<A> {
    const LITE: bool = cfg!(feature = "router-lite");
    const MAX_PEX_PEERS: usize = if LITE { 16 } else { 128 };
    const MAX_PENDING: usize = if LITE { 12 } else { usize::MAX };
    let mut seen = HashSet::<SocketAddr>::new();
    let mut addrs = addrs_stream;

    let semaphore = tokio::sync::Semaphore::new(if LITE { 3 } else { 128 });
    // Keep room for the original sources even when a peer sends a full list.
    let pex_slots = tokio::sync::Semaphore::new(if LITE { 1 } else { 16 });
    let (pex_tx, mut pex_rx) = tokio::sync::mpsc::channel(MAX_PEX_PEERS);
    let mut pex_count = 0;

    let read_info_guarded = |addr, from_pex| {
        let semaphore = &semaphore;
        let pex_slots = &pex_slots;
        let connector = connector.clone();
        let client_name_and_version = client_name_and_version.clone();
        let pex = pex_filter.map(|allow| peer_info_reader::MetadataPex {
            tx: pex_tx.clone(),
            allow,
        });
        async move {
            let _pex_slot = if from_pex {
                Some(pex_slots.acquire().await?)
            } else {
                None
            };
            let token = semaphore.acquire().await?;
            let ret = peer_info_reader::read_metainfo_from_peer(
                addr,
                peer_id,
                info_hash,
                peer_connection_options,
                // This shouldn't be called anyway as we aren't reading/writing to disk, so it's
                // ok not to use a shared one.
                BlockingSpawner::new(1),
                connector,
                client_name_and_version,
                pex,
            )
            .instrument(debug_span!("read_metainfo_from_peer", ?addr))
            .await
            .with_context(|| format!("error reading metainfo from {addr}"));
            drop(token);
            ret.map(|(info, bytes)| (addr, info, bytes))
        }
    };

    let mut unordered = FuturesUnordered::new();

    for a in initial_addrs.into_iter().take(MAX_PENDING) {
        if seen.insert(a) {
            unordered.push(read_info_guarded(a, false));
        }
    }

    let mut addrs_completed = false;

    loop {
        // The last peer may have queued a PEX batch and closed in the same poll.
        let pex_pending = pex_count < MAX_PEX_PEERS && !pex_rx.is_empty();
        if addrs_completed && unordered.is_empty() && !pex_pending {
            return ReadMetainfoResult::ChannelClosed { seen };
        }

        tokio::select! {
            done = unordered.next(), if !unordered.is_empty() => {
                match done {
                    Some(Ok((source, info, info_bytes))) => {
                        return ReadMetainfoResult::Found {
                            source,
                            info,
                            info_bytes,
                            seen,
                            rx: addrs,
                        };
                    }
                    Some(Err(e)) => {
                        debug!("{:#}", e);
                    },
                    None => unreachable!()
                }
            }

            next_addr = addrs.next(), if !addrs_completed && unordered.len() < MAX_PENDING => {
                match next_addr {
                    Some(addr) => {
                        if seen.insert(addr) {
                            unordered.push(read_info_guarded(addr, false));
                        }
                        continue;
                    },
                    None => {
                        addrs_completed = true;
                    },
                }
            }

            Some(addr) = pex_rx.recv(), if pex_filter.is_some()
                && pex_count < MAX_PEX_PEERS && unordered.len() < MAX_PENDING => {
                if seen.insert(addr) {
                    unordered.push(read_info_guarded(addr, true));
                    pex_count += 1;
                    if pex_count == MAX_PEX_PEERS {
                        pex_rx.close();
                    }
                }
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use dht::{DhtBuilder, Id20};
    use librqbit_core::peer_id::generate_peer_id;

    use super::*;
    use std::{
        str::FromStr,
        sync::{Arc, Once},
    };

    static LOG_INIT: Once = Once::new();

    fn init_logging() {
        #[allow(unused_must_use)]
        LOG_INIT.call_once(|| {
            // pretty_env_logger::try_init();
        })
    }

    #[tokio::test]
    #[ignore]
    async fn read_metainfo_from_dht() {
        init_logging();

        let info_hash = Id20::from_str("cab507494d02ebb1178b38f2e9d7be299c86b862").unwrap();
        let dht = DhtBuilder::new().await.unwrap();

        let peer_rx = dht.get_peers(info_hash, None);
        let peer_id = generate_peer_id(b"-xx1234-");
        match read_metainfo_from_peer_receiver(
            peer_id,
            info_hash,
            Vec::new(),
            peer_rx,
            None,
            Arc::new(StreamConnector::new(Default::default()).await.unwrap()),
            crate::client_name_and_version().to_owned(),
            None,
        )
        .await
        {
            ReadMetainfoResult::Found { info, .. } => dbg!(info),
            ReadMetainfoResult::ChannelClosed { .. } => todo!("should not have happened"),
        };
    }
}
