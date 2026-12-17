use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    time::{Duration, Instant, SystemTime},
};

use anyhow::Result;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{CONNECTION, DEVICE, DIRECTORY};

const GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
const MULTICAST: SocketAddrV4 = SocketAddrV4::new(GROUP, 1900);
const SERVER: &str = concat!(
    "CrabServer/1.0 UPnP/1.0 DLNADOC/1.50 CrabServer/",
    env!("CARGO_PKG_VERSION")
);

struct Device {
    id: String,
    location: String,
}

impl Device {
    fn targets(&self) -> [&str; 5] {
        ["upnp:rootdevice", &self.id, DEVICE, DIRECTORY, CONNECTION]
    }

    fn usn(&self, target: &str) -> String {
        if target == self.id {
            return self.id.clone();
        }
        format!("{}::{target}", self.id)
    }

    fn reply(&self, target: &str) -> String {
        let date = httpdate::fmt_http_date(SystemTime::now());
        let usn = self.usn(target);
        let location = &self.location;
        format!(
            "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=120\r\nDATE: {date}\r\nEXT:\r\n\
             LOCATION: {location}\r\nSERVER: {SERVER}\r\nST: {target}\r\nUSN: {usn}\r\n\r\n"
        )
    }

    async fn notify(&self, socket: &UdpSocket, alive: bool) -> Result<()> {
        for target in self.targets() {
            let usn = self.usn(target);
            let extra = if alive {
                format!(
                    "NTS: ssdp:alive\r\nCACHE-CONTROL: max-age=120\r\nLOCATION: {}\r\nSERVER: {SERVER}\r\n",
                    self.location
                )
            } else {
                "NTS: ssdp:byebye\r\n".into()
            };
            let msg = format!(
                "NOTIFY * HTTP/1.1\r\nHOST: {MULTICAST}\r\nNT: {target}\r\nUSN: {usn}\r\n{extra}\r\n"
            );
            socket.send_to(msg.as_bytes(), MULTICAST).await?;
        }
        Ok(())
    }
}

fn search(request: &[u8]) -> Option<&str> {
    let mut lines = std::str::from_utf8(request).ok()?.lines();
    if lines.next()? != "M-SEARCH * HTTP/1.1" {
        return None;
    }
    let mut discovery = false;
    let mut target = None;
    for line in lines.take_while(|line| !line.is_empty()) {
        let (key, value) = line.split_once(':')?;
        if key.eq_ignore_ascii_case("MAN") {
            discovery = value
                .trim()
                .trim_matches('"')
                .eq_ignore_ascii_case("ssdp:discover");
        } else if key.eq_ignore_ascii_case("ST") {
            target = Some(value.trim());
        }
    }
    target.filter(|_| discovery)
}

fn listen(ip: Ipv4Addr) -> Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.set_nonblocking(true)?;
    socket.set_multicast_if_v4(&ip)?;
    socket.set_multicast_ttl_v4(2)?;
    socket.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 1900).into())?;
    socket.join_multicast_v4(&GROUP, &ip)?;
    Ok(UdpSocket::from_std(socket.into())?)
}

pub(super) async fn serve(
    ip: Ipv4Addr,
    port: u16,
    id: Uuid,
    cancel: CancellationToken,
) -> Result<()> {
    let device = Device {
        id: format!("uuid:{id}"),
        location: format!("http://{ip}:{port}/dlna/device.xml"),
    };
    let socket = listen(ip)?;
    let mut tick = tokio::time::interval(Duration::from_secs(30));
    let mut window = Instant::now();
    let mut remaining = 30;
    let mut bytes = [0; 2048];
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return device.notify(&socket, false).await,
            _ = tick.tick() => device.notify(&socket, true).await?,
            result = socket.recv_from(&mut bytes) => {
                let (n, sender) = result?;
                let SocketAddr::V4(sender) = sender else { continue };
                if !sender.ip().is_private() && !sender.ip().is_link_local() {
                    continue;
                }
                let Some(st) = search(&bytes[..n]) else { continue };
                if window.elapsed() >= Duration::from_secs(1) {
                    window = Instant::now();
                    remaining = 30;
                }
                for target in device.targets() {
                    if remaining > 0 && (st == "ssdp:all" || st.eq_ignore_ascii_case(target)) {
                        remaining -= 1;
                        let _ = socket.send_to(device.reply(target).as_bytes(), sender).await;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_requires_discovery_and_returns_consistent_identifiers() {
        let packet =
            b"M-SEARCH * HTTP/1.1\r\nMan: \"ssdp:discover\"\r\nST: upnp:rootdevice\r\n\r\n";
        let target = search(packet).unwrap();
        let device = Device {
            id: "uuid:example".into(),
            location: "http://192.168.1.7:8090/dlna/device.xml".into(),
        };
        let response = device.reply(target);
        assert!(response.contains("USN: uuid:example::upnp:rootdevice\r\n"));
        assert!(response.contains("ST: upnp:rootdevice\r\n"));
        assert!(response.contains(&device.location));
        assert_eq!(device.usn("uuid:example"), "uuid:example");
        assert!(search(b"M-SEARCH * HTTP/1.1\r\nST: ssdp:all\r\n").is_none());
        assert!(search(b"NOTIFY * HTTP/1.1\r\n").is_none());
    }
}
