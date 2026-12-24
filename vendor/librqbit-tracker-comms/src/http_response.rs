//! CrabServer limits HTTP tracker replies before handing them to the bencode parser.

use std::{fmt, io::Read, time::Duration};

use anyhow::{Result, bail};
use flate2::bufread::MultiGzDecoder;
use reqwest::header::{ACCEPT_ENCODING, CONTENT_ENCODING};
use url::Url;

const MAX_REPLY: usize = 128 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug)]
pub(crate) struct TooLarge;

impl fmt::Display for TooLarge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HTTP tracker reply exceeds {MAX_REPLY} bytes")
    }
}

impl std::error::Error for TooLarge {}

pub(crate) async fn fetch(client: &reqwest::Client, url: Url) -> Result<Vec<u8>> {
    let mut response = client
        .get(url)
        .header(ACCEPT_ENCODING, "gzip")
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    if !response.status().is_success() {
        bail!("tracker responded with {}", response.status());
    }
    if response
        .content_length()
        .is_some_and(|len| len > MAX_REPLY as u64)
    {
        return Err(TooLarge.into());
    }

    let mut encodings = response.headers().get_all(CONTENT_ENCODING).iter();
    let gzip = match encodings.next() {
        None => false,
        Some(value) if value.as_bytes().eq_ignore_ascii_case(b"identity") => false,
        Some(value) if value.as_bytes().eq_ignore_ascii_case(b"gzip") => true,
        Some(_) => bail!("unsupported tracker content encoding"),
    };
    if encodings.next().is_some() {
        bail!("multiple tracker content encodings");
    }

    // Length may be unknown. Drop the response on the first over-limit chunk,
    // without waiting for EOF or accepting a truncated list of peers.
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        if chunk.len() > MAX_REPLY - body.len() {
            return Err(TooLarge.into());
        }
        body.extend_from_slice(&chunk);
    }
    if !gzip {
        return Ok(body);
    }

    // Count all gzip members together. One extra byte distinguishes an
    // exact-limit response from one that still has compressed data to emit.
    let mut decoded = Vec::new();
    MultiGzDecoder::new(body.as_slice())
        .take(MAX_REPLY as u64 + 1)
        .read_to_end(&mut decoded)?;
    if decoded.len() > MAX_REPLY {
        return Err(TooLarge.into());
    }
    Ok(decoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use std::io::Write;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
        time::timeout,
    };

    async fn reply(headers: &str, body: &[u8]) -> Result<Vec<u8>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = Url::parse(&format!("http://{}/announce", listener.local_addr()?))?;
        let client = reqwest::Client::builder().no_proxy().no_gzip().build()?;
        let serve = async {
            let (mut socket, _) = listener.accept().await?;
            let mut reader = BufReader::new(&mut socket).lines();
            while let Some(line) = reader.next_line().await? {
                if line.is_empty() {
                    break;
                }
            }
            let head = format!("HTTP/1.1 200 OK\r\n{headers}\r\n\r\n");
            socket.write_all(head.as_bytes()).await?;
            socket.write_all(body).await?;
            // Deliberately keep the connection open. An oversized reply must
            // be rejected before the tracker finishes sending the body.
            Ok::<_, std::io::Error>(socket)
        };
        let (socket, result) = timeout(Duration::from_secs(3), async {
            tokio::join!(serve, fetch(&client, url))
        })
        .await?;
        drop(socket?);
        result
    }

    #[tokio::test]
    async fn oversized_length_is_rejected_without_reading_the_body() {
        let headers = format!("Content-Length: {}", MAX_REPLY + 1);
        let error = reply(&headers, &[]).await.unwrap_err();
        assert!(error.is::<TooLarge>(), "{error:#}");
    }

    #[tokio::test]
    async fn chunked_limit_is_cumulative_and_inclusive() -> Result<()> {
        let headers = "Transfer-Encoding: chunked";
        let mut chunks = Vec::new();
        for _ in 0..2 {
            let size = MAX_REPLY / 2;
            write!(chunks, "{size:x}\r\n")?;
            chunks.resize(chunks.len() + size, b'a');
            chunks.extend_from_slice(b"\r\n");
        }
        let end = chunks.len();
        chunks.extend_from_slice(b"0\r\n\r\n");
        assert_eq!(reply(headers, &chunks).await?, vec![b'a'; MAX_REPLY]);
        chunks.truncate(end);
        chunks.extend_from_slice(b"1\r\nb\r\n");
        let error = reply(headers, &chunks).await.unwrap_err();
        assert!(error.is::<TooLarge>(), "{error:#}");
        Ok(())
    }

    #[tokio::test]
    async fn gzip_limit_counts_all_decoded_members() -> Result<()> {
        let gzip = |data: &[u8]| {
            let mut stream = GzEncoder::new(Vec::new(), Compression::fast());
            stream.write_all(data)?;
            stream.finish()
        };
        let headers = |size| format!("Content-Encoding: gzip\r\nContent-Length: {size}");
        let data = vec![b'a'; MAX_REPLY];
        let mut compressed = gzip(&data)?;
        assert_eq!(reply(&headers(compressed.len()), &compressed).await?, data);
        compressed.extend(gzip(b"b")?);
        let error = reply(&headers(compressed.len()), &compressed)
            .await
            .unwrap_err();
        assert!(error.is::<TooLarge>(), "{error:#}");
        let error = reply(&headers(MAX_REPLY + 1), &[]).await.unwrap_err();
        assert!(error.is::<TooLarge>(), "{error:#}");
        Ok(())
    }
}
