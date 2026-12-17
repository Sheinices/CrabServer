use std::{net::IpAddr, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{
    net::{TcpStream, lookup_host},
    time::{Instant, sleep, sleep_until, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, client_async_tls_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};
use url::Url;

use super::{
    Id, Options, Swarm,
    channel::{self, Offer, Peer},
};
use crate::links::is_public;

const MESSAGE_LIMIT: usize = 64 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(10);
const OFFER_TTL: Duration = Duration::from_secs(30);
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

// The WebTorrent protocol represents each byte as a Unicode code point
// from U+0000 to U+00FF in JSON, including the info hash and offer IDs.
fn binary(id: Id) -> String {
    id.into_iter().map(char::from).collect()
}

fn id(value: &Value) -> Option<&str> {
    let s = value.as_str()?;
    (s.chars().count() == 20 && s.chars().all(|c| u32::from(c) <= 255)).then_some(s)
}

async fn connect(url: &Url, options: &Options) -> Result<(Socket, IpAddr)> {
    ensure!(url.scheme() == "wss", "secure WebSocket required");
    let host = url
        .host_str()
        .context("missing tracker host")?
        .trim_matches(['[', ']']);
    let port = url
        .port_or_known_default()
        .context("missing tracker port")?;
    let addresses: Vec<_> = lookup_host((host, port))
        .await?
        .filter(|addr| {
            (options.ipv6 || addr.is_ipv4()) && (options.allow_local || is_public(addr.ip()))
        })
        .take(8)
        .collect();
    ensure!(!addresses.is_empty(), "no permitted tracker address");
    let stream = TcpStream::connect(&addresses[..]).await?;
    let ip = stream.local_addr()?.ip();
    let config = WebSocketConfig::default()
        .read_buffer_size(8192)
        .write_buffer_size(8192)
        .max_frame_size(Some(MESSAGE_LIMIT))
        .max_message_size(Some(MESSAGE_LIMIT));
    #[cfg(test)]
    let connector = options
        .tls
        .clone()
        .map(tokio_tungstenite::Connector::Rustls);
    // Apple mobile platforms and Android use a system trust service. Loading
    // a desktop-style list of PEM files there would leave WSS without roots.
    #[cfg(all(
        not(test),
        any(target_os = "android", target_os = "ios", target_os = "tvos")
    ))]
    let connector = {
        use rustls_platform_verifier::ConfigVerifierExt;
        use tokio_rustls::rustls::ClientConfig;

        let client = ClientConfig::with_platform_verifier()?;
        Some(tokio_tungstenite::Connector::Rustls(client.into()))
    };
    #[cfg(not(any(test, target_os = "android", target_os = "ios", target_os = "tvos")))]
    let connector = None;
    let (ws, _) =
        client_async_tls_with_config(url.as_str(), stream, Some(config), connector).await?;
    Ok((ws, ip))
}

async fn send(ws: &mut Socket, message: Value) -> Result<()> {
    timeout(
        IO_TIMEOUT,
        ws.send(Message::Text(message.to_string().into())),
    )
    .await??;
    Ok(())
}

pub(super) async fn run(swarm: Swarm, url: Url) {
    let mut backoff = 5;
    loop {
        let start = Instant::now();
        let _ = session(&swarm, &url).await;
        // Avoid including tracker URLs, SDP or passkeys in logs.
        tracing::debug!("WebTorrent tracker disconnected");
        if start.elapsed() > Duration::from_secs(90) {
            backoff = 5;
        }
        sleep(Duration::from_secs(backoff)).await;
        backoff = (backoff * 2).min(300);
    }
}

struct Pending {
    id: String,
    offer: Offer,
    expires: Instant,
}

async fn announce(
    swarm: &Swarm,
    ws: &mut Socket,
    ip: IpAddr,
    first: bool,
) -> Result<Option<Pending>> {
    let stats = swarm.stats.get();
    let mut message = json!({
        "action": "announce",
        "info_hash": binary(swarm.info_hash),
        "peer_id": binary(swarm.peer_id),
        "uploaded": stats.uploaded_bytes,
        "downloaded": stats.downloaded_bytes,
        "left": if stats.total_bytes == 0 { 1 } else { stats.get_left_to_download_bytes() },
        "numwant": 0,
    });
    if first {
        message["event"] = json!("started");
    }
    let mut pending = None;
    if let Ok(peer) = Peer::new(&swarm.transport, ip).await {
        let (offer, sdp) = peer.offer()?;
        let mut bytes = [0u8; 20];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
            .map_err(|_| anyhow::anyhow!("could not generate offer ID"))?;
        let offer_id = binary(bytes);
        message["numwant"] = json!(1);
        message["offers"] = json!([{"offer_id": offer_id, "offer": sdp}]);
        pending = Some(Pending {
            id: offer_id,
            offer,
            expires: Instant::now() + OFFER_TTL,
        });
    }
    send(ws, message).await?;
    Ok(pending)
}

async fn session(swarm: &Swarm, url: &Url) -> Result<()> {
    let (mut ws, ip) = timeout(IO_TIMEOUT, connect(url, &swarm.transport.options)).await??;
    let hash = binary(swarm.info_hash);
    let our_id = binary(swarm.peer_id);
    let mut pending = announce(swarm, &mut ws, ip, true).await?;
    let mut interval = Duration::from_secs(120);
    let mut next = Instant::now() + interval;
    let mut answer_after = Instant::now();
    loop {
        let deadline = pending.as_ref().map_or(next, |p| p.expires.min(next));
        let incoming = tokio::select! {
            _ = sleep_until(deadline) => {
                drop(pending.take());
                if Instant::now() >= next {
                    pending = announce(swarm, &mut ws, ip, false).await?;
                    next = Instant::now() + interval;
                }
                continue;
            }
            result = ws.next() => result.context("tracker closed")??,
        };
        let message = match incoming {
            Message::Text(text) => serde_json::from_slice::<Value>(text.as_bytes()),
            Message::Binary(bytes) => serde_json::from_slice::<Value>(&bytes),
            Message::Close(_) => return Ok(()),
            Message::Ping(_) => {
                timeout(IO_TIMEOUT, ws.flush()).await??;
                continue;
            }
            _ => continue,
        };
        let Ok(message) = message else { continue };
        if message["action"] != "announce" || message["info_hash"] != hash {
            continue;
        }
        if message.get("failure reason").is_some() {
            bail!("tracker rejected announce");
        }
        if let Some(seconds) = message["interval"].as_u64() {
            interval = Duration::from_secs(seconds.clamp(45, 1800));
            next = Instant::now() + interval;
        }
        let Some(remote) = id(&message["peer_id"]).filter(|remote| *remote != our_id) else {
            continue;
        };
        let Some(offer_id) = id(&message["offer_id"]) else {
            continue;
        };
        if let Some(answer) = channel::description(&message, "answer") {
            if pending.as_ref().is_some_and(|p| p.id == offer_id)
                && let Some(pending) = pending.take()
                && let Ok(peer) = pending.offer.finish(answer)
            {
                peer.start(swarm.clone());
            }
            continue;
        }
        let Some(offer) = channel::description(&message, "offer") else {
            continue;
        };
        if Instant::now() < answer_after {
            continue;
        }
        answer_after = Instant::now() + Duration::from_secs(2);
        let Ok(mut peer) = Peer::new(&swarm.transport, ip).await else {
            continue;
        };
        let Ok(answer) = peer.accept(offer) else {
            continue;
        };
        let response = json!({
            "action": "announce",
            "info_hash": hash,
            "peer_id": our_id,
            "to_peer_id": remote,
            "offer_id": offer_id,
            "answer": answer,
        });
        send(&mut ws, response).await?;
        peer.start(swarm.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_ids_are_twenty_bytes_even_with_nulls_and_non_ascii() {
        let mut hash = [0xff; 20];
        hash[2] = 0;
        hash[19] = 0x80;
        let serialized = serde_json::to_string(&binary(hash)).unwrap();
        let value: Value = serde_json::from_str(&serialized).unwrap();
        assert_eq!(
            id(&value)
                .unwrap()
                .chars()
                .map(|c| c as u8)
                .collect::<Vec<_>>(),
            hash
        );
        assert!(id(&json!("🍎".repeat(20))).is_none());
        assert!(id(&json!("too short")).is_none());
    }
}
