use std::{fs::File, io::SeekFrom, time::UNIX_EPOCH};

use axum::{
    body::{Body, Bytes},
    http::{HeaderMap, Method},
    response::Response,
};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use super::{Result, missing};
use crate::http::range::{Part, Plan};

pub(super) struct Media {
    file: File,
    length: u64,
    mime: &'static str,
    modified: u64,
    tag: String,
}

impl Media {
    pub(super) fn new(file: File, mime: &'static str, max: u64) -> Result<Self> {
        let metadata = file.metadata().map_err(|_| missing())?;
        let length = metadata.len();
        if !metadata.is_file() || (max > 0 && length > max) {
            return Err(missing());
        }
        let timestamp = metadata
            .modified()
            .ok()
            .and_then(|v| v.duration_since(UNIX_EPOCH).ok())
            .unwrap_or_default();
        let tag = format!("\"local-{length:x}-{:x}\"", timestamp.as_nanos());
        Ok(Self {
            file,
            length,
            mime,
            modified: timestamp.as_secs(),
            tag,
        })
    }

    pub(super) fn serve(self, headers: &HeaderMap, method: Method) -> Response {
        let mut plan = match Plan::build(headers, self.length, self.mime, &self.tag, self.modified)
        {
            Ok(plan) => plan,
            Err(response) => return *response,
        };
        if method == Method::HEAD {
            return plan.respond(Body::empty());
        }
        let file = tokio::fs::File::from_std(self.file);
        let parts = std::mem::take(&mut plan.parts);
        let suffix = std::mem::take(&mut plan.suffix);
        plan.respond(Body::from_stream(read_parts(file, parts, suffix)))
    }
}

fn read_parts(
    mut file: tokio::fs::File,
    parts: Vec<Part>,
    suffix: Bytes,
) -> impl futures_util::Stream<Item = std::io::Result<Bytes>> {
    async_stream::try_stream! {
        for part in parts {
            if !part.prefix.is_empty() {
                yield part.prefix;
            }
            file.seek(SeekFrom::Start(part.span.start)).await?;
            let mut left = part.span.end - part.span.start;
            while left > 0 {
                let mut data = vec![0; left.min(64 * 1024) as usize];
                file.read_exact(&mut data).await?;
                left -= data.len() as u64;
                yield Bytes::from(data);
            }
            if !suffix.is_empty() {
                yield Bytes::from_static(b"\r\n");
            }
        }
        if !suffix.is_empty() {
            yield suffix;
        }
    }
}
