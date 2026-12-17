//! A single unauthenticated STUN binding exchange on the peer's own socket.
//! ICE connectivity checks and their message integrity are handled by str0m.

use std::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use tokio::{
    net::{UdpSocket, lookup_host},
    time::{Instant, timeout, timeout_at},
};

use super::Options;
use crate::links::is_public;

const COOKIE: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];

pub(super) async fn mapped_address(socket: &UdpSocket, options: &Options) -> Result<SocketAddr> {
    let v4 = socket.local_addr()?.is_ipv4();
    let addresses = timeout(Duration::from_secs(3), lookup_host(&options.stun)).await??;
    let server = addresses
        .into_iter()
        .find(|addr| addr.is_ipv4() == v4 && (options.allow_local || is_public(addr.ip())))
        .context("no usable STUN server address")?;

    let mut request = [0u8; 20];
    request[1] = 1;
    request[4..8].copy_from_slice(&COOKIE);
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut request[8..])
        .map_err(|_| anyhow::anyhow!("could not generate STUN transaction ID"))?;

    let mut buf = [0u8; 1024];
    for delay in [500, 1000] {
        socket.send_to(&request, server).await?;
        let until = Instant::now() + Duration::from_millis(delay);
        while let Ok(packet) = timeout_at(until, socket.recv_from(&mut buf)).await {
            let (n, src) = packet?;
            if src == server
                && let Some(addr) = parse(&request, &buf[..n])
                && addr.is_ipv4() == v4
                && (options.allow_local || is_public(addr.ip()))
            {
                return Ok(addr);
            }
        }
    }
    bail!("STUN server did not return a usable address")
}

fn parse(request: &[u8; 20], reply: &[u8]) -> Option<SocketAddr> {
    let header = reply.get(..20)?;
    let len = u16::from_be_bytes([header[2], header[3]]) as usize;
    if header[..2] != [1, 1] || header[4..] != request[4..] || reply.len() != 20 + len {
        return None;
    }

    let mut attrs = &reply[20..];
    while let Some(header) = attrs.get(..4) {
        let kind = u16::from_be_bytes([header[0], header[1]]);
        let size = u16::from_be_bytes([header[2], header[3]]) as usize;
        let value = attrs.get(4..4 + size)?;
        attrs = attrs.get(4 + size.next_multiple_of(4)..)?;
        if kind != 0x0020 || size < 4 {
            continue;
        }
        let port = u16::from_be_bytes([value[2] ^ COOKIE[0], value[3] ^ COOKIE[1]]);
        let mut octets = [0u8; 16];
        for (byte, (masked, mask)) in octets.iter_mut().zip(value[4..].iter().zip(&request[4..])) {
            *byte = masked ^ mask;
        }
        let ip = match (value[1], size) {
            (1, 8) => IpAddr::from([octets[0], octets[1], octets[2], octets[3]]),
            (2, 20) => IpAddr::from(octets),
            _ => return None,
        };
        return (port != 0).then_some(SocketAddr::new(ip, port));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_matching_complete_xor_mapped_address_is_accepted() {
        let mut request = [17; 20];
        request[4..8].copy_from_slice(&COOKIE);
        for address in ["8.8.8.8:56789", "[2001:4860:4860::8888]:12345"] {
            let addr: SocketAddr = address.parse().unwrap();
            let (family, octets) = match addr.ip() {
                IpAddr::V4(ip) => (1, ip.octets().to_vec()),
                IpAddr::V6(ip) => (2, ip.octets().to_vec()),
            };
            let mut reply = request.to_vec();
            reply[..4].copy_from_slice(&[1, 1, 0, (16 + octets.len()) as u8]);
            // Unknown attributes may have padding to a four-byte boundary.
            reply.extend([0x80, 0x22, 0, 1, 42, 0, 0, 0]);
            reply.extend([0, 32, 0, (4 + octets.len()) as u8, 0, family]);
            reply.extend((addr.port() ^ 0x2112).to_be_bytes());
            reply.extend(
                octets
                    .iter()
                    .zip(&request[4..])
                    .map(|(byte, mask)| byte ^ mask),
            );
            assert_eq!(parse(&request, &reply), Some(addr));
            for len in 0..reply.len() {
                assert!(parse(&request, &reply[..len]).is_none());
            }
            reply[19] ^= 1;
            assert!(parse(&request, &reply).is_none());
        }
    }
}
