use std::{
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use str0m::{
    Candidate, Event, IceConnectionState, Input, Output, Rtc,
    change::{SdpAnswer, SdpOffer, SdpPendingOffer},
    channel::ChannelId,
    net::{Protocol, Receive},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
    net::UdpSocket,
    sync::OwnedSemaphorePermit,
    time::{sleep_until, timeout},
};

use super::{Swarm, Transport, stun};
use crate::links::is_public;

const MESSAGE: usize = 16 * 1024;
const MAX_SDP: usize = 24 * 1024;
const SETUP_TIMEOUT: Duration = Duration::from_secs(20);

pub(super) struct Peer {
    socket: UdpSocket,
    rtc: Box<Rtc>,
    local: SocketAddr,
    allow_local: bool,
    _permit: OwnedSemaphorePermit,
}

pub(super) struct Offer {
    peer: Peer,
    pending: SdpPendingOffer,
}

impl Peer {
    pub(super) async fn new(transport: &Transport, ip: IpAddr) -> Result<Self> {
        let permit = transport.channels.clone().try_acquire_owned()?;
        let socket = UdpSocket::bind((ip, 0)).await?;
        let local = socket.local_addr()?;
        let options = &transport.options;
        let mut rtc = Box::new(
            Rtc::builder()
                .set_sctp_max_buffered_amount(256 * 1024)
                .set_sctp_max_message_size(256 * 1024)
                .build(Instant::now()),
        );
        rtc.add_local_candidate(Candidate::host(local, "udp")?)
            .context("invalid host candidate")?;
        if !is_public(ip) && !options.allow_local {
            ensure!(
                !options.stun.is_empty(),
                "a STUN server is required behind NAT"
            );
            let public = stun::mapped_address(&socket, options).await?;
            rtc.add_local_candidate(Candidate::server_reflexive(public, local, "udp")?)
                .context("invalid mapped candidate")?;
        }
        Ok(Self {
            socket,
            rtc,
            local,
            allow_local: options.allow_local,
            _permit: permit,
        })
    }

    fn description(&self, kind: &str, sdp: String) -> Value {
        let sdp = if self.allow_local || is_public(self.local.ip()) {
            sdp
        } else {
            // str0m needs the host candidate internally for its ICE checks.
            // Signal only the public mapping when connecting to Internet peers.
            sdp.lines()
                .filter(|line| !(line.starts_with("a=candidate:") && line.contains(" typ host")))
                .map(|line| format!("{line}\r\n"))
                .collect()
        };
        json!({"type": kind, "sdp": sdp})
    }

    pub(super) fn offer(mut self) -> Result<(Offer, Value)> {
        let mut change = self.rtc.sdp_api();
        change.add_channel(uuid::Uuid::new_v4().simple().to_string());
        let (sdp, pending) = change.apply().context("missing WebRTC offer")?;
        let message = self.description("offer", sdp.to_sdp_string());
        Ok((
            Offer {
                peer: self,
                pending,
            },
            message,
        ))
    }

    pub(super) fn accept(&mut self, sdp: &str) -> Result<Value> {
        let offer = SdpOffer::from_sdp_string(sdp)?;
        let answer = self.rtc.sdp_api().accept_offer(offer)?;
        Ok(self.description("answer", answer.to_sdp_string()))
    }

    pub(super) fn start(mut self, swarm: Swarm) {
        tokio::spawn(async move {
            // A live BitTorrent stream owns the channel independently of
            // tracker reconnects. A pending handshake ends with its torrent.
            let opened = tokio::select! {
                _ = swarm.ready.closed() => return,
                result = timeout(SETUP_TIMEOUT, self.open()) => result,
            };
            let Ok(Ok((id, addr))) = opened else {
                return;
            };
            let Ok(stream) = swarm.publish(addr).await else {
                return;
            };
            drop(swarm);
            if self.bridge(id, stream).await.is_err() {
                tracing::debug!("WebTorrent data channel closed");
            }
        });
    }

    fn allowed(&self, addr: SocketAddr) -> bool {
        addr.port() != 0
            && addr.is_ipv4() == self.local.is_ipv4()
            && addr != self.local
            && !addr.ip().is_multicast()
            && !addr.ip().is_unspecified()
            && (self.allow_local || is_public(addr.ip()))
    }

    async fn transmit(&self, packet: &str0m::net::Transmit) -> Result<()> {
        if packet.proto == Protocol::Udp && self.allowed(packet.destination) {
            self.socket
                .send_to(&packet.contents, packet.destination)
                .await?;
        }
        Ok(())
    }

    fn receive(&mut self, src: SocketAddr, packet: &[u8]) -> Result<()> {
        if !self.allowed(src) {
            return Ok(());
        }
        let Ok(contents) = packet.try_into() else {
            return Ok(());
        };
        let input = Input::Receive(
            Instant::now(),
            Receive {
                proto: Protocol::Udp,
                source: src,
                destination: self.local,
                contents,
            },
        );
        if self.rtc.accepts(&input) {
            self.rtc.handle_input(input)?;
        }
        Ok(())
    }

    async fn open(&mut self) -> Result<(ChannelId, SocketAddr)> {
        let mut packet = vec![0u8; 8192];
        let mut nominated = None;
        while self.rtc.is_alive() {
            match self.rtc.poll_output()? {
                Output::Transmit(out) => {
                    // DTLS is sent on the nominated pair. STUN requests can
                    // still target other candidates until ICE settles.
                    if matches!(out.contents.first(), Some(20..=63))
                        && self.allowed(out.destination)
                    {
                        nominated = Some(out.destination);
                    }
                    self.transmit(&out).await?;
                }
                Output::Event(Event::ChannelOpen(id, _)) => {
                    return Ok((id, nominated.context("missing DTLS endpoint")?));
                }
                Output::Event(Event::IceConnectionStateChange(
                    IceConnectionState::Disconnected,
                )) => break,
                Output::Event(_) => {}
                Output::Timeout(until) => {
                    tokio::select! {
                        _ = sleep_until(until.into()) => {
                            self.rtc.handle_input(Input::Timeout(Instant::now()))?;
                        }
                        result = self.socket.recv_from(&mut packet) => {
                            let (len, src) = result?;
                            self.receive(src, &packet[..len])?;
                        }
                    }
                }
            }
        }
        bail!("WebRTC connection closed before opening a channel")
    }

    async fn bridge(&mut self, id: ChannelId, mut stream: DuplexStream) -> Result<()> {
        let mut packet = vec![0u8; 8192];
        let mut block = vec![0u8; MESSAGE];
        let mut pending = 0;
        while self.rtc.is_alive() {
            let until = match self.rtc.poll_output()? {
                Output::Transmit(out) => {
                    self.transmit(&out).await?;
                    continue;
                }
                Output::Event(event) => {
                    match event {
                        Event::ChannelData(data) if data.id == id && data.binary => {
                            timeout(Duration::from_secs(15), stream.write_all(&data.data))
                                .await??;
                        }
                        Event::ChannelClose(_) | Event::ChannelOpen(_, _) => break,
                        Event::IceConnectionStateChange(IceConnectionState::Disconnected) => break,
                        _ => {}
                    }
                    continue;
                }
                Output::Timeout(until) => until,
            };

            // Hold at most one unsent block. If SCTP is full, wait for an ACK
            // or timer instead of accumulating an unbounded queue in memory.
            if pending > 0 {
                let mut channel = self.rtc.channel(id).context("closed channel")?;
                if channel.write(true, &block[..pending])? {
                    pending = 0;
                    continue;
                }
            }
            tokio::select! {
                result = stream.read(&mut block), if pending == 0 => {
                    pending = result?;
                    if pending == 0 {
                        break;
                    }
                }
                result = self.socket.recv_from(&mut packet) => {
                    let (len, src) = result?;
                    self.receive(src, &packet[..len])?;
                }
                _ = sleep_until(until.into()) => {
                    self.rtc.handle_input(Input::Timeout(Instant::now()))?;
                }
            }
        }
        self.rtc.disconnect();
        Ok(())
    }
}

impl Offer {
    pub(super) fn finish(mut self, sdp: &str) -> Result<Peer> {
        let answer = SdpAnswer::from_sdp_string(sdp)?;
        self.peer
            .rtc
            .sdp_api()
            .accept_answer(self.pending, answer)?;
        Ok(self.peer)
    }
}

pub(super) fn description<'a>(message: &'a Value, kind: &str) -> Option<&'a str> {
    let value = message.get(kind)?;
    let sdp = value.get("sdp")?.as_str()?;
    if value.get("type")? != kind || sdp.len() > MAX_SDP {
        return None;
    }
    let mut media = sdp.lines().filter(|line| line.starts_with("m="));
    if !media.next()?.starts_with("m=application ") || media.next().is_some() {
        return None;
    }
    // A data-only WebTorrent peer needs very few ICE candidates.
    (sdp.matches("a=candidate:").count() <= 32).then_some(sdp)
}
