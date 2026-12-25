use std::io::Write;

use anyhow::{Context, Result};
use axum::{
    body::Body,
    response::{IntoResponse, Response},
};
use futures_util::stream;
use tokio::sync::OwnedSemaphorePermit;

use super::{ApiError, App, escape};
use crate::{library::Status, store::Snapshot};

pub enum Format {
    Full,
    Summary,
    Magnets,
}

/// Hold one consistent view of the library, then release the edit lock before
/// the first write. A slow client only retains the current chunk and the index.
struct Export {
    items: std::vec::IntoIter<Status>,
    records: Snapshot,
    format: Format,
    first: bool,
    _permit: OwnedSemaphorePermit,
}

impl Export {
    fn chunk(mut self) -> Result<(Vec<u8>, Option<Self>)> {
        let html = matches!(self.format, Format::Magnets);
        let mut out = Vec::with_capacity(64 * 1024);
        if self.first {
            if html {
                out.extend_from_slice(
                    b"<!doctype html><meta charset=utf-8><title>CrabServer</title><div>",
                );
            } else {
                out.push(b'[');
            }
        }
        for mut status in &mut self.items {
            if html {
                if !status.saved {
                    continue;
                }
                let record = self
                    .records
                    .record(&status.hash)?
                    .context("missing library record")?;
                write!(
                    out,
                    "<p><a href=\"{}\">magnet:?xt=urn:btih:{}</a> {}</p>",
                    escape(&record.magnet()),
                    record.hash,
                    escape(&record.labels.title)
                )?;
            } else {
                if matches!(self.format, Format::Summary) {
                    status.file_stats = None;
                    status.torrs_hash = None;
                    status.labels.data.clear();
                } else if status.in_database() {
                    // Only data was dropped by Record::compact. Keep the
                    // category resolved for the same snapshot as the summary.
                    status.labels.data = self
                        .records
                        .record(&status.hash)?
                        .context("missing library record")?
                        .labels
                        .data;
                }
                if !self.first {
                    out.push(b',');
                }
                serde_json::to_writer(&mut out, &status)?;
            }
            self.first = false;
            if out.len() >= 48 * 1024 {
                return Ok((out, Some(self)));
            }
        }
        out.extend_from_slice(if html { b"</div>" } else { b"]" });
        Ok((out, None))
    }
}

pub async fn render(app: &App, format: Format) -> super::Result<Response> {
    let permit = app
        .exports
        .clone()
        .try_acquire_owned()
        .map_err(ApiError::busy)?;
    let (items, records) = app.library.snapshot().await?;
    let mime = match format {
        Format::Magnets => "text/html; charset=utf-8",
        _ => "application/json",
    };
    let export = Export {
        items: items.into_iter(),
        records,
        format,
        first: true,
        _permit: permit,
    };
    let chunks = stream::try_unfold(Some(export), |state| async move {
        let Some(export) = state else {
            return Ok::<_, anyhow::Error>(None);
        };
        Ok(Some(tokio::task::spawn_blocking(|| export.chunk()).await??))
    });
    Ok(([("content-type", mime)], Body::from_stream(chunks)).into_response())
}
