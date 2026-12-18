//! At most one idle reader between adjacent HLS requests. It holds a normal
//! worker permit. New work can reclaim the permit immediately, including a
//! metadata probe or subtitles from another session.

use std::{process::Stdio, sync::Arc, time::Duration};

use anyhow::{Context, Result, ensure};
use parking_lot::Mutex;
use tempfile::NamedTempFile;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufWriter},
    process::Child,
    sync::{AcquireError, OwnedSemaphorePermit, Semaphore, TryAcquireError},
};
use tokio_util::task::AbortOnDropHandle;
use uuid::Uuid;

use super::{
    ApiError, App, Job, Part, Request, Session, VERSION, Worker, container, probe,
    protocol::{MAX_CHUNK, MAX_SEGMENT},
};
use crate::http;

const KEEP_ALIVE: Duration = Duration::from_secs(2);

pub(in crate::http::hls) struct Workers {
    permits: Arc<Semaphore>,
    idle: Arc<Mutex<Option<Idle>>>,
}

struct Idle {
    generation: Uuid,
    next: u32,
    decoder: Decoder,
    timer: AbortOnDropHandle<()>,
}

struct Decoder {
    child: Child,
    bridge: probe::Input,
    permit: OwnedSemaphorePermit,
}

impl Workers {
    pub fn new() -> Self {
        Self {
            permits: Arc::new(Semaphore::new(2)),
            idle: Arc::default(),
        }
    }

    pub fn try_acquire(&self) -> Result<OwnedSemaphorePermit, TryAcquireError> {
        let mut idle = self.idle.lock();
        self.permits
            .clone()
            .try_acquire_owned()
            .or_else(|err| idle.take().map(|old| old.decoder.permit).ok_or(err))
    }

    pub async fn acquire(&self) -> Result<OwnedSemaphorePermit, AcquireError> {
        if let Ok(permit) = self.try_acquire() {
            return Ok(permit);
        }
        self.permits.clone().acquire_owned().await
    }

    fn resume(&self, generation: Uuid, number: u32) -> Option<Decoder> {
        let mut idle = self.idle.lock();
        if idle.as_ref()?.generation != generation {
            return None;
        }
        // A seek drops the old reader before we open a new HTTP bridge.
        let previous = idle.take()?;
        (previous.next == number).then_some(previous.decoder)
    }

    fn park(&self, decoder: Decoder, session: &Session, next: u32) {
        let mut idle = self.idle.lock();
        if next >= session.count()
            || session.cancel.is_cancelled()
            || (idle.is_none() && self.permits.available_permits() == 0)
        {
            return;
        }

        let generation = session.generation;
        let cancel = session.cancel.clone();
        let storage = Arc::downgrade(&self.idle);
        // A TV with a full HLS buffer may wait for one segment to play
        // before asking for the next. Keep the lightweight remux reader
        // across that pause, avoiding extra reads of the MKV header/index.
        let keep_alive = if session.boundaries().is_some() {
            let previous = session.seconds(next - 1);
            KEEP_ALIVE + Duration::from_secs_f64(previous.clamp(2.0, 8.0))
        } else {
            KEEP_ALIVE
        };
        let timer = tokio::spawn(async move {
            tokio::select! {
                _ = tokio::time::sleep(keep_alive) => {}
                _ = cancel.cancelled() => {}
            }
            if let Some(storage) = storage.upgrade() {
                let mut slot = storage.lock();
                if slot
                    .as_ref()
                    .is_some_and(|entry| entry.timer.abort_handle().id() == tokio::task::id())
                {
                    slot.take();
                }
            }
        });
        *idle = Some(Idle {
            generation,
            next,
            decoder,
            timer: AbortOnDropHandle::new(timer),
        });
    }
}

async fn read_part(
    mut input: impl AsyncRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
) -> Result<()> {
    let mut buffer = vec![0; MAX_CHUNK];
    let mut total = 0u64;
    loop {
        let count = input.read_u32().await? as usize;
        if count == 0 {
            break;
        }
        total += count as u64;
        ensure!(
            count <= buffer.len() && total <= MAX_SEGMENT,
            "invalid GStreamer output length"
        );
        input.read_exact(&mut buffer[..count]).await?;
        output.write_all(&buffer[..count]).await?;
    }
    ensure!(total > 32, "empty GStreamer segment");
    output.flush().await?;
    Ok(())
}

impl Decoder {
    async fn part(&mut self, session: &Session, n: u32, request: Option<Request>) -> Result<Part> {
        let commands = self.child.stdin.as_mut().context("missing worker input")?;
        if let Some(request) = request {
            let mut data = serde_json::to_vec(&request)?;
            data.push(b'\n');
            commands.write_all(&data).await?;
        } else {
            commands.write_u64(session.start_ns(n + 1)).await?;
        }
        let input = self
            .child
            .stdout
            .as_mut()
            .context("missing worker output")?;
        let temp = NamedTempFile::new()?;
        let file = tokio::fs::File::from_std(temp.reopen()?);
        read_part(input, BufWriter::with_capacity(2 * MAX_CHUNK, file)).await?;
        let plan = session.native.as_ref().context("missing GStreamer plan")?;
        let start = plan.presentation_start(session.start_ns(n));
        tokio::task::spawn_blocking(move || Part::gstreamer(temp, n, start)).await?
    }
}

impl Worker {
    pub(in crate::http::hls) async fn part(
        &self,
        app: &App,
        workers: &Workers,
        session: &Session,
        n: u32,
    ) -> http::Result<Part> {
        let plan = session.native.as_ref().ok_or_else(ApiError::missing)?;
        let (mut decoder, request) = if let Some(decoder) = workers.resume(session.generation, n) {
            (decoder, None)
        } else {
            let permit = workers.acquire().await.map_err(ApiError::busy)?;
            let bridge = probe::Input::open(
                app,
                session.active.clone(),
                &session.file,
                Some(session.access),
            )
            .await?;
            let copy = !plan.boundaries.is_empty();
            let continuous = if copy {
                self.capabilities.continuous_remux
            } else {
                self.capabilities.continuous
            };
            // Use the same timestamp and preroll handling for a seek to
            // the final GOP as for any other remux window.
            if !continuous || (!copy && n + 1 == session.count()) {
                return self
                    .single(&bridge.url, session, n)
                    .await
                    .map_err(ApiError::busy);
            }
            let segment = plan.job(session, n);
            let request = Request {
                protocol: VERSION,
                url: bridge.url.clone(),
                container: container(&session.file).map_err(ApiError::bad)?,
                job: if copy {
                    Job::Remux(segment)
                } else {
                    Job::Transcode(segment)
                },
            };
            let child = self
                .command(Stdio::piped())
                .spawn()
                .map_err(ApiError::busy)?;
            (
                Decoder {
                    child,
                    bridge,
                    permit,
                },
                Some(request),
            )
        };

        match decoder.part(session, n, request).await {
            Ok(part) => {
                workers.park(decoder, session, n + 1);
                Ok(part)
            }
            Err(error) => {
                // A failed worker cannot leave a partial segment in the
                // cache. Retry the requested window on the original reader.
                tracing::debug!(%error, "retrying a single GStreamer segment");
                drop(decoder.child);
                self.single(&decoder.bridge.url, session, n)
                    .await
                    .map_err(ApiError::busy)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_reads_one_complete_reply_at_a_time() -> Result<()> {
        let mut wire = Vec::new();
        for size in [100, MAX_CHUNK, 0, 256, 0] {
            wire.extend_from_slice(&(size as u32).to_be_bytes());
            wire.resize(wire.len() + size, 42);
        }
        let mut input = wire.as_slice();
        let mut first = Vec::new();
        read_part(&mut input, &mut first).await?;
        assert_eq!(first, vec![42; MAX_CHUNK + 100]);

        let mut second = Vec::new();
        read_part(&mut input, &mut second).await?;
        assert_eq!(second, vec![42; 256]);
        assert!(input.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn rejects_empty_truncated_and_oversized_replies() {
        for invalid in [
            vec![0; 4],
            vec![0, 0, 0, 64, 1, 2, 3],
            (MAX_CHUNK as u32 + 1).to_be_bytes().to_vec(),
            u32::MAX.to_be_bytes().to_vec(),
        ] {
            assert!(
                read_part(invalid.as_slice(), tokio::io::sink())
                    .await
                    .is_err()
            );
        }
    }
}
