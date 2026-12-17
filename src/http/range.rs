use std::{
    ops::Range,
    time::{Duration, UNIX_EPOCH},
};

use axum::{
    body::Body,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use bytes::Bytes;

const MAX_RANGES: usize = 16;

#[derive(Debug)]
pub struct Part {
    pub prefix: Bytes,
    pub span: Range<u64>,
}

#[derive(Debug)]
pub struct Plan {
    pub parts: Vec<Part>,
    pub suffix: Bytes,
    pub headers: HeaderMap,
    pub status: StatusCode,
}

fn number(value: &str) -> Option<u64> {
    let v = value.trim();
    if v.is_empty() || !v.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    v.parse().ok()
}

fn parse(value: &str, len: u64) -> Option<Vec<Range<u64>>> {
    let (unit, ranges) = value.split_once('=')?;
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return None;
    }
    let mut result = Vec::new();
    let mut total = 0u64;
    for (index, item) in ranges.split(',').enumerate() {
        if index >= MAX_RANGES {
            return None;
        }
        let (start, end) = item.trim().split_once('-')?;
        let span = if start.is_empty() {
            len.saturating_sub(number(end)?)..len
        } else {
            let start = number(start)?;
            let end = if end.is_empty() {
                len
            } else {
                number(end)?.saturating_add(1).min(len)
            };
            start..end
        };
        if !span.is_empty() {
            total = total.checked_add(span.end - span.start)?;
            if total > len {
                return None;
            }
            result.push(span);
        }
    }
    (!result.is_empty()).then_some(result)
}

fn has_tag(value: &str, tag: &str) -> bool {
    value
        .split(',')
        .map(str::trim)
        .any(|s| s == "*" || s.trim_start_matches("W/") == tag)
}

impl Plan {
    pub fn build(
        request: &HeaderMap,
        length: u64,
        mime: &str,
        tag: &str,
        timestamp: u64,
    ) -> Result<Self, Box<Response>> {
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT_RANGES, "bytes".parse().unwrap());
        headers.insert(header::CACHE_CONTROL, "private, no-cache".parse().unwrap());
        headers.insert(header::ETAG, tag.parse().expect("internal ETag"));
        let modified = UNIX_EPOCH + Duration::from_secs(timestamp.min(253402300799));
        let date = httpdate::fmt_http_date(modified);
        if timestamp != 0 {
            headers.insert(header::LAST_MODIFIED, date.parse().unwrap());
        }
        let field = |key| request.get(key).and_then(|v| v.to_str().ok());
        if let Some(value) = field(header::IF_MATCH)
            && !has_tag(value, tag)
        {
            return Err(Box::new(
                (StatusCode::PRECONDITION_FAILED, headers).into_response(),
            ));
        }
        let unchanged = match field(header::IF_NONE_MATCH) {
            Some(value) => has_tag(value, tag),
            None => {
                timestamp != 0
                    && field(header::IF_MODIFIED_SINCE)
                        .and_then(|s| httpdate::parse_http_date(s).ok())
                        .is_some_and(|time| time >= modified)
            }
        };
        if unchanged {
            return Err(Box::new(
                (StatusCode::NOT_MODIFIED, headers).into_response(),
            ));
        }
        let range = field(header::RANGE).filter(|_| {
            field(header::IF_RANGE)
                .is_none_or(|value| value == tag || (timestamp != 0 && value == date))
        });
        let (status, spans) = if let Some(value) = range {
            let Some(spans) = parse(value, length) else {
                headers.insert(
                    header::CONTENT_RANGE,
                    format!("bytes */{length}").parse().unwrap(),
                );
                return Err(Box::new(
                    (StatusCode::RANGE_NOT_SATISFIABLE, headers).into_response(),
                ));
            };
            (StatusCode::PARTIAL_CONTENT, spans)
        } else {
            (StatusCode::OK, std::iter::once(0..length).collect())
        };

        let mut content_length = 0;
        let mut parts = Vec::new();
        let multi = spans.len() > 1;
        let boundary = format!("crab_{:x}_{length:x}", std::process::id());
        for span in spans {
            let mut prefix = Bytes::new();
            if status == StatusCode::PARTIAL_CONTENT {
                let content = format!("bytes {}-{}/{length}", span.start, span.end - 1);
                if multi {
                    prefix = format!(
                        "--{boundary}\r\nContent-Type: {mime}\r\nContent-Range: {content}\r\n\r\n"
                    )
                    .into();
                    content_length += prefix.len() as u64 + 2;
                } else {
                    headers.insert(header::CONTENT_RANGE, content.parse().unwrap());
                }
            }
            content_length += span.end - span.start;
            parts.push(Part { prefix, span });
        }
        let mut suffix = Bytes::new();
        let content_type = if multi {
            suffix = format!("--{boundary}--\r\n").into();
            content_length += suffix.len() as u64;
            format!("multipart/byteranges; boundary={boundary}")
        } else {
            mime.to_owned()
        };
        headers.insert(header::CONTENT_TYPE, content_type.parse().unwrap());
        headers.insert(header::CONTENT_LENGTH, content_length.into());
        Ok(Self {
            parts,
            suffix,
            headers,
            status,
        })
    }

    pub fn respond(self, body: Body) -> Response {
        (self.status, self.headers, body).into_response()
    }

    pub fn serve_bytes(self, bytes: Bytes, head: bool) -> Response {
        if head {
            return self.respond(Body::empty());
        }
        let mut output = Vec::new();
        for part in &self.parts {
            output.push(part.prefix.clone());
            output.push(bytes.slice(part.span.start as usize..part.span.end as usize));
            if !self.suffix.is_empty() {
                output.push(Bytes::from_static(b"\r\n"));
            }
        }
        output.push(self.suffix.clone());
        let stream = futures_util::stream::iter(output.into_iter().map(Ok::<_, std::io::Error>));
        self.respond(Body::from_stream(stream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_suffix_and_open_ranges_without_overflow() {
        assert_eq!(parse("bytes=-12", 10).unwrap().first().unwrap(), &(0..10));
        assert_eq!(parse("bytes=7-", 10).unwrap().first().unwrap(), &(7..10));
        assert_eq!(parse("bytes=7-18446744073709551615", 10).unwrap()[0], 7..10);
        assert_eq!(parse("bytes=0-1, 20-30, -2", 10).unwrap(), [0..2, 8..10]);
        for invalid in [
            "bytes=-0",
            "bytes=-",
            "bytes=10-",
            "chars=4-6",
            "bytes=9-8",
            "bytes=0-,0-",
        ] {
            assert!(parse(invalid, 10).is_none(), "{invalid}");
        }
    }

    #[tokio::test]
    async fn multipart_exact_length_and_if_range() {
        let mut request = HeaderMap::new();
        request.insert(header::RANGE, "bytes=0-1,4-".parse().unwrap());
        let make =
            |request: &HeaderMap| Plan::build(request, 6, "video/mp4", "\"abc\"", 0).unwrap();
        let response = make(&request).serve_bytes(Bytes::from_static(b"abcdef"), false);
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        let len = response.headers()[header::CONTENT_LENGTH]
            .to_str()
            .unwrap()
            .parse::<usize>()
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(body.len(), len);
        let text = std::str::from_utf8(&body).unwrap();
        assert!(text.contains("bytes 0-1/6\r\n\r\nab\r\n"));
        assert!(text.contains("bytes 4-5/6\r\n\r\nef\r\n"));
        request.insert(header::IF_RANGE, "\"old\"".parse().unwrap());
        assert_eq!(make(&request).status, StatusCode::OK);
    }
}
