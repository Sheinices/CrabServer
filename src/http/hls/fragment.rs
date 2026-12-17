mod gstreamer;

use std::{
    collections::VecDeque,
    io::{Read, Seek, SeekFrom, Write},
    ops::Range,
};

use anyhow::{Context, ensure};
use axum::{
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{HeaderMap, Method},
    response::Response,
};
use tempfile::NamedTempFile;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

use super::{ApiError, App, Result, Session, encode, service};
use crate::http::range::Plan;

#[derive(Default)]
pub(super) struct Cache {
    init: Option<Bytes>,
    recent: VecDeque<Part>,
}

pub(super) struct Part {
    number: u32,
    file: NamedTempFile,
    init: Bytes,
    size: u64,
}

impl Part {
    pub fn prepare(
        mut file: NamedTempFile,
        number: u32,
        start: u32,
        rate: u32,
    ) -> anyhow::Result<Self> {
        let size = file.as_file().metadata()?.len();
        ensure!(
            (32..=64 * 1024 * 1024).contains(&size),
            "unexpected segment size"
        );
        let mut header = vec![0; size.min(512 * 1024) as usize];
        file.rewind()?;
        file.read_exact(&mut header)?;
        let moof = find(&header, *b"moof").context("missing fragment box")?;
        ensure!(moof.start > 8, "missing initialization segment");
        let offset = moof.start - 8;
        let fragment = &mut header[moof];
        rebase(fragment, number, start, rate)?;
        file.seek(SeekFrom::Start(offset as u64))?;
        file.write_all(&header[offset..])?;
        header.truncate(offset);
        header.shrink_to_fit();
        Ok(Self {
            number,
            file,
            init: Bytes::from(header),
            size: size - offset as u64,
        })
    }
}

/// Parse only boxes emitted by our muxers. Never scan the encoded
/// video for four-byte strings, since those can occur in the payload.
fn boxes(data: &[u8]) -> impl Iterator<Item = ([u8; 4], Range<usize>)> + '_ {
    let mut pos = 0usize;
    std::iter::from_fn(move || {
        let header = data.get(pos..pos.checked_add(8)?)?;
        let len = u32::from_be_bytes(header[..4].try_into().ok()?) as usize;
        let kind = header[4..8].try_into().ok()?;
        let end = pos.checked_add(len)?;
        if len < 8 || end > data.len() {
            return None;
        }
        let contents = pos + 8..end;
        pos = end;
        Some((kind, contents))
    })
}

fn find(data: &[u8], kind: [u8; 4]) -> Option<Range<usize>> {
    boxes(data)
        .find(|(tag, _)| *tag == kind)
        .map(|(_, range)| range)
}

fn rebase(moof: &mut [u8], number: u32, start: u32, rate: u32) -> anyhow::Result<()> {
    let header = find(moof, *b"mfhd").context("missing fragment header")?;
    let sequence = moof[header]
        .get_mut(4..8)
        .context("invalid fragment header")?;
    sequence.copy_from_slice(&(number + 1).to_be_bytes());
    let tracks: Vec<_> = boxes(moof)
        .filter_map(|(tag, range)| (tag == *b"traf").then_some(range))
        .collect();
    ensure!((1..=2).contains(&tracks.len()), "unexpected track count");
    for track in tracks {
        let traf = &mut moof[track];
        let tfhd = find(traf, *b"tfhd").context("missing track header")?;
        let tfdt = find(traf, *b"tfdt").context("missing decode time")?;
        let id = u32::from_be_bytes(
            traf[tfhd]
                .get(4..8)
                .context("invalid track header")?
                .try_into()?,
        );
        let timescale = match id {
            1 => 90_000,
            2 => rate,
            _ => anyhow::bail!("unexpected track identifier"),
        };
        let time = &mut traf[tfdt];
        ensure!(time.len() == 12 && time[0] == 1, "unsupported tfdt version");
        let timestamp = u64::from(start) * u64::from(timescale);
        time[4..].copy_from_slice(&timestamp.to_be_bytes());
    }
    Ok(())
}

impl Session {
    async fn part(&self, app: &App, number: u32) -> Result<(tokio::fs::File, u64, u64)> {
        if number >= self.count() {
            return Err(ApiError::missing());
        }
        let mut cache = self.segments.lock().await;
        let part = match cache.recent.iter().position(|part| part.number == number) {
            Some(index) => cache.recent.remove(index).unwrap(),
            None => match encode::part(app, self, number).await {
                Ok(part) => part,
                Err(error)
                    if cache.init.is_none()
                        && service(app)?
                            .native
                            .as_ref()
                            .is_some_and(|worker| worker.capabilities.x264)
                        && self.native.as_ref().is_some_and(|plan| plan.use_software()) =>
                {
                    // Once the first init.mp4 is published, changing encoder
                    // could invalidate its SPS/PPS. Only retry before that.
                    tracing::warn!(?error, "retrying initial segment with x264");
                    encode::part(app, self, number).await?
                }
                Err(error) => return Err(error),
            },
        };
        let file = part.file.reopen().map_err(ApiError::busy)?;
        let result = (
            tokio::fs::File::from_std(file),
            part.init.len() as u64,
            part.size,
        );
        cache.init.get_or_insert_with(|| part.init.clone());
        cache.recent.push_front(part);
        cache.recent.truncate(2);
        Ok(result)
    }
}

#[derive(serde::Deserialize)]
pub struct InitQuery {
    #[serde(default)]
    segment: u32,
}

pub async fn init(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(query): Query<InitQuery>,
    method: Method,
    headers: HeaderMap,
) -> Result<Response> {
    let session = service(&app)?.lookup(&id)?;
    if query.segment >= session.count() {
        return Err(ApiError::missing());
    }
    if session.segments.lock().await.init.is_none() {
        session.part(&app, query.segment).await?;
    }
    let bytes = session
        .segments
        .lock()
        .await
        .init
        .clone()
        .ok_or_else(ApiError::missing)?;
    let tag = format!("\"{}-init\"", session.generation);
    match Plan::build(&headers, bytes.len() as u64, "video/mp4", &tag, 0) {
        Ok(plan) => Ok(plan.serve_bytes(bytes, method == Method::HEAD)),
        Err(response) => Ok(*response),
    }
}

pub async fn segment(
    State(app): State<App>,
    Path((id, name)): Path<(String, String)>,
    method: Method,
    headers: HeaderMap,
) -> Result<Response> {
    let session = service(&app)?.lookup(&id)?;
    let number = name
        .strip_suffix(".m4s")
        .and_then(|n| n.parse().ok())
        .ok_or_else(ApiError::missing)?;
    let (mut file, offset, length) = session.part(&app, number).await?;
    let tag = format!("\"{}-{number}\"", session.generation);
    let mut plan = match Plan::build(&headers, length, "video/iso.segment", &tag, 0) {
        Ok(plan) => plan,
        Err(response) => return Ok(*response),
    };
    if method == Method::HEAD {
        return Ok(plan.respond(Body::empty()));
    }
    let parts = std::mem::take(&mut plan.parts);
    let suffix = std::mem::take(&mut plan.suffix);
    let stream = async_stream::stream! {
        use futures_util::StreamExt;
        // Keep this viewer out of the idle session eviction list.
        let _session = session;
        for part in parts {
            if !part.prefix.is_empty() {
                yield Ok(part.prefix);
            }
            if let Err(error) = file.seek(SeekFrom::Start(offset + part.span.start)).await {
                yield Err(error);
                return;
            }
            let reader = (&mut file).take(part.span.end - part.span.start);
            let mut chunks = ReaderStream::with_capacity(reader, 64 * 1024);
            while let Some(chunk) = chunks.next().await {
                yield chunk;
            }
            if !suffix.is_empty() {
                yield Ok(Bytes::from_static(b"\r\n"));
            }
        }
        if !suffix.is_empty() {
            yield Ok(suffix);
        }
    };
    Ok(plan.respond(Body::from_stream(stream)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_generated_headers() {
        assert!(find(b"\x00\x00\x00\x00moof", *b"moof").is_none());
        assert!(find(b"\xff\xff\xff\xffmoof", *b"moof").is_none());
        assert!(rebase(&mut [0; 20], 0, 0, 48000).is_err());
    }
}
