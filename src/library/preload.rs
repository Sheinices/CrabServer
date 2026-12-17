use std::sync::Arc;

use anyhow::Result;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::{Active, Library};
use crate::{
    config::MIB,
    engine::{Live, Reader},
    metainfo::File,
};

#[derive(Default)]
pub(super) struct Preload {
    pub busy: bool,
    pub target: u64,
    pub loaded: u64,
    pub parked: Vec<Reader>,
    index: usize,
    pieces: u64,
    cancel: CancellationToken,
}

impl Preload {
    fn stop(&mut self, keep_progress: bool) {
        self.cancel.cancel();
        self.parked.clear();
        self.busy = false;
        self.pieces = 0;
        if !keep_progress || self.loaded < self.target {
            self.loaded = 0;
            self.target = 0;
        }
    }
}

impl Active {
    pub(super) fn stop_preload(&self) {
        self.preload.lock().stop(false);
    }

    /// Keep a warm next episode through seeks and HLS segment requests
    /// only when it leaves enough space for foreground reads.
    pub fn prepare_reader(&self, live: &Live, playing: Option<usize>) {
        let mut state = self.preload.lock();
        let same = playing == Some(state.index);
        let slots = live.cache.capacity / live.cache.piece_length;
        if same || state.pieces > slots / 2 || state.pieces + live.playback_pieces() >= slots {
            state.stop(same);
        }
    }
}

impl Library {
    pub async fn preload(self: &Arc<Self>, active: &Arc<Active>, file: File) -> Result<()> {
        let settings = self.settings();
        let wanted = (settings.capacity(&self.args) * u64::from(settings.preload_cache) / 100)
            .min(file.length);
        if wanted == 0 {
            active.stop_preload();
            return Ok(());
        }
        let live = self.start(active).await?;
        let (head, tail) = windows(&live, &file, wanted);
        let piece = live.cache.piece_length;
        let pieces = (file.offset % piece + head).div_ceil(piece)
            + if tail == 0 {
                0
            } else {
                let start = file.offset + file.length - tail;
                (start % piece + tail).div_ceil(piece)
            };
        let cancel = active.cancel.child_token();
        {
            let mut state = active.preload.lock();
            if state.index == file.id && (state.busy || !state.parked.is_empty()) {
                return Ok(());
            }
            state.cancel.cancel();
            let playing = live.playback_pieces();
            if playing > 0 && pieces + playing > live.cache.capacity / piece {
                state.stop(false);
                return Ok(());
            }
            *state = Preload {
                busy: true,
                target: head + tail,
                pieces,
                index: file.id,
                cancel: cancel.clone(),
                ..Default::default()
            };
        }
        let active = active.clone();
        tokio::spawn(async move {
            let result = tokio::select! {
                _ = cancel.cancelled() => return,
                result = timeout(settings.timeout(), warm(&active, &live, &file, head, tail, &cancel)) => result,
            };
            let mut state = active.preload.lock();
            if !cancel.is_cancelled() {
                state.busy = false;
                active.touch();
                match result {
                    Ok(Ok(readers)) => state.parked = readers,
                    _ => {
                        // PRISMA stops waiting for a stalled preload only when
                        // stat is working and preload_size has returned to zero.
                        state.stop(false);
                        tracing::debug!("preload stopped before reaching target");
                    }
                }
            }
        });
        Ok(())
    }
}

fn windows(live: &Live, file: &File, wanted: u64) -> (u64, u64) {
    let piece = live.cache.piece_length;
    let slots = live.cache.capacity / piece;
    if live.cache.total <= live.cache.capacity && wanted == file.length {
        return (wanted, 0);
    }
    if slots < 4 {
        return (wanted.min(slots.max(1) * piece - file.offset % piece), 0);
    }
    // A window can intersect an extra piece at either end of a multi-file torrent.
    let target = wanted.min((slots - 2) * piece);
    let tail = if target == file.length {
        0
    } else {
        (target / 4).min(8 * MIB)
    };
    (target - tail, tail)
}

async fn warm(
    active: &Active,
    live: &Arc<Live>,
    file: &File,
    head: u64,
    tail: u64,
    cancel: &CancellationToken,
) -> Result<Vec<Reader>> {
    // Park both windows through the handoff to the player. Advancing a reader
    // releases the verified pieces behind it to the progressive scheduler.
    let mut readers = vec![live.park(file, 0, head).await?];
    if tail > 0 {
        readers.push(live.park(file, file.length - tail, tail).await?);
    }
    loop {
        let changed = live.cache.changed.notified();
        let loaded = live.cache.verified_in(file.offset, head)
            + live
                .cache
                .verified_in(file.offset + file.length - tail, tail);
        {
            let mut state = active.preload.lock();
            if cancel.is_cancelled() {
                return Ok(Vec::new());
            }
            state.loaded = loaded;
        }
        if loaded >= head + tail {
            return Ok(readers);
        }
        changed.await;
    }
}
