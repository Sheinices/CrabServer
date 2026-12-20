use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Result;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::{Active, Library};
use crate::{
    config::MIB,
    engine::{Live, Reader},
    metainfo::File,
};

// External players buffer at their own resume position after probing the
// container. Warm only the header and index before handing them the URL.
const EXTERNAL_PRELOAD_LIMIT: u64 = 8 * MIB;

#[derive(Default)]
pub(super) struct Preload {
    pub busy: bool,
    pub target: u64,
    pub loaded: u64,
    pub parked: Vec<Reader>,
    index: usize,
    requested: u64,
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
        self.preload_for_player(active, file, false).await
    }

    pub(crate) async fn preload_for_player(
        self: &Arc<Self>,
        active: &Arc<Active>,
        file: File,
        external: bool,
    ) -> Result<()> {
        let settings = self.settings();
        let mut wanted = (settings.capacity(&self.args) * u64::from(settings.preload_cache) / 100)
            .min(file.length);
        if external && settings.adaptive_preload {
            wanted = wanted.min(EXTERNAL_PRELOAD_LIMIT);
        }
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
            // Reuse a larger warm window, but let a normal request expand
            // a short external preload without losing already verified bytes.
            if state.index == file.id
                && state.requested >= head + tail
                && (state.busy || !state.parked.is_empty())
            {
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
                requested: head + tail,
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
                result = timeout(
                    settings.timeout(),
                    warm(&active, &live, &file, head, tail, settings.adaptive_preload, &cancel),
                ) => result,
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

// Keep the configured preload as the upper bound. Only relax the head
// requirement after measuring freshly verified bytes, never a cache hit.
fn required_head(head: u64, fresh: u64, elapsed: Duration) -> u64 {
    if head <= 8 * MIB || fresh < 8 * MIB {
        return head;
    }
    let rate = fresh as f64 / elapsed.as_secs_f64().max(0.001);
    if rate >= (8 * MIB) as f64 {
        (head / 2).max(8 * MIB)
    } else if rate >= (4 * MIB) as f64 {
        (head * 3 / 4).max(8 * MIB)
    } else {
        head
    }
}

async fn warm(
    active: &Active,
    live: &Arc<Live>,
    file: &File,
    head: u64,
    tail: u64,
    adaptive: bool,
    cancel: &CancellationToken,
) -> Result<Vec<Reader>> {
    // Park both windows through the handoff to the player. Advancing a reader
    // releases the verified pieces behind it to the progressive scheduler.
    let tail_offset = file.offset + file.length - tail;
    let adaptive = adaptive && tail > 0 && head > 8 * MIB;
    let initial = if adaptive {
        live.cache.verified_in(file.offset, head) + live.cache.verified_in(tail_offset, tail)
    } else {
        0
    };
    let started = Instant::now();
    let mut readers = vec![live.park(file, 0, head).await?];
    if tail > 0 {
        readers.push(live.park(file, file.length - tail, tail).await?);
    }
    loop {
        let changed = live.cache.changed.notified();
        let tail_loaded = live.cache.verified_in(tail_offset, tail);
        let loaded = live.cache.verified_in(file.offset, head) + tail_loaded;
        let mut ready = loaded >= head + tail;
        if adaptive && !ready && tail_loaded == tail {
            let prefix = required_head(head, loaded.saturating_sub(initial), started.elapsed());
            // A high total can hide a hole at the very start of the movie.
            ready = prefix < head
                && live.cache.buffered_ahead(file.offset, file.offset + prefix) == prefix;
        }
        {
            let mut state = active.preload.lock();
            if cancel.is_cancelled() {
                return Ok(Vec::new());
            }
            state.loaded = loaded;
            if ready {
                state.target = loaded;
            }
        }
        if ready {
            return Ok(readers);
        }
        changed.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptive_head_respects_small_windows_slow_swarms_and_cached_bytes() {
        let head = 24 * MIB;
        let second = Duration::from_secs(1);
        assert_eq!(required_head(5 * MIB, 10 * MIB, second), 5 * MIB);
        assert_eq!(required_head(head, 0, second), head);
        assert_eq!(required_head(head, 7 * MIB, second / 2), head);
        assert_eq!(required_head(head, 10 * MIB, second * 4), head);
        assert_eq!(required_head(head, 10 * MIB, second * 2), 18 * MIB);
        assert_eq!(required_head(head, 10 * MIB, second), 12 * MIB);
        assert_eq!(required_head(10 * MIB, 10 * MIB, second), 8 * MIB);
    }
}
