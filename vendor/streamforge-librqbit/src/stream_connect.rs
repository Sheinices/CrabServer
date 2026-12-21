// Modified by CrabServer. See PATCH.md for MSE and WebTorrent.
use std::{net::SocketAddr, sync::Arc};

use anyhow::{Context, bail};
use librqbit_dualstack_sockets::ConnectOpts;
use librqbit_utp::{BindDevice, UtpSocketUdp};
use serde::Serialize;
use tracing::debug;

use crate::{
    Error, PeerConnectionOptions, Result,
    type_aliases::{BoxAsyncReadVectored, BoxAsyncWrite},
    vectored_traits::AsyncReadVectoredIntoCompat,
};

/// Optional WebTorrent adapter owned by the embedding application. An address
/// is published only after a data channel has opened. It can be consumed
/// exactly once, and only by the torrent for which the channel was created.
pub trait WebTorrent: std::fmt::Debug + Send + Sync {
    fn peers(
        &self,
        info_hash: [u8; 20],
        peer_id: [u8; 20],
        trackers: Vec<url::Url>,
        stats: Arc<dyn tracker_comms::TorrentStatsProvider>,
    ) -> crate::type_aliases::PeerStream;

    fn take(&self, info_hash: [u8; 20], addr: SocketAddr) -> Option<tokio::io::DuplexStream>;
}

#[derive(Debug, Clone, Copy, Serialize)]
pub enum ConnectionKind {
    #[serde(rename = "tcp")]
    Tcp,
    #[serde(rename = "utp")]
    Utp,
    #[serde(rename = "socks")]
    Socks,
    #[serde(rename = "webrtc")]
    WebRtc,
}

pub(crate) type PeerSocket = (ConnectionKind, BoxAsyncReadVectored, BoxAsyncWrite);

pub(crate) enum PeerRoute {
    WebRtc(PeerSocket),
    Single(ConnectionKind),
    TcpAndUtp,
}

impl std::fmt::Display for ConnectionKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConnectionKind::Tcp => f.write_str("tcp"),
            ConnectionKind::Utp => f.write_str("uTP"),
            ConnectionKind::Socks => f.write_str("socks"),
            ConnectionKind::WebRtc => f.write_str("WebRTC"),
        }
    }
}

pub struct ConnectionOptions {
    // socks5://[username:password@]host:port
    // If set, all outgoing connections will go through the proxy over TCP.
    pub proxy_url: Option<String>,
    // TCP outgoing connections are enabled by default
    pub enable_tcp: bool,
    pub peer_opts: Option<PeerConnectionOptions>,
}

impl Default for ConnectionOptions {
    fn default() -> Self {
        Self {
            enable_tcp: true,
            proxy_url: None,
            peer_opts: None,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct SocksProxyConfig {
    pub host: String,
    pub port: u16,
    pub username_password: Option<(String, String)>,
}

#[derive(Default, Debug, Clone)]
pub(crate) struct StreamConnectorArgs {
    pub webtorrent: Option<Arc<dyn WebTorrent>>,
    pub enable_tcp: bool,
    pub prefer_encryption: bool,
    pub force_encryption: bool,
    pub socks_proxy_config: Option<SocksProxyConfig>,
    pub utp_socket: Option<Arc<UtpSocketUdp>>,
    pub bind_device: Option<BindDevice>,
    pub ipv4_only: bool,
}

impl SocksProxyConfig {
    /// socks5h:// resolves hostnames via the proxy; socks5:// resolves them locally.
    pub fn parse(url: &str) -> anyhow::Result<Self> {
        let url = ::url::Url::parse(url).context("invalid proxy URL")?;
        match url.scheme() {
            "socks5" | "socks5h" => {}
            other => anyhow::bail!("unsupported proxy URL scheme \"{other}\""),
        }
        let host = url.host_str().context("missing host")?;
        let port = url.port().context("missing port")?;
        let up = url
            .password()
            .map(|p| (url.username().to_owned(), p.to_owned()));
        Ok(Self {
            host: host.to_owned(),
            port,
            username_password: up,
        })
    }

    async fn connect(
        &self,
        addr: SocketAddr,
    ) -> tokio_socks::Result<(
        impl tokio::io::AsyncRead + Unpin + 'static,
        impl tokio::io::AsyncWrite + Unpin + 'static,
    )> {
        let proxy_addr = (self.host.as_str(), self.port);

        let stream = if let Some((username, password)) = self.username_password.as_ref() {
            tokio_socks::tcp::Socks5Stream::connect_with_password(
                proxy_addr,
                addr,
                username.as_str(),
                password.as_str(),
            )
            .await?
        } else {
            tokio_socks::tcp::Socks5Stream::connect(proxy_addr, addr).await?
        };

        Ok(tokio::io::split(stream))
    }
}

gen_stats!(SingleStatAtomic SingleStatSnapshot, [
    attempts u64,
    successes u64,
    errors u64
], []);
gen_stats!(PerFamilyAtomic PerFamilySnapshot, [], [
    v4 SingleStatAtomic SingleStatSnapshot,
    v6 SingleStatAtomic SingleStatSnapshot
]);
gen_stats!(ConnectStatsAtomic ConnectStatsSnapshot, [], [
    webrtc PerFamilyAtomic PerFamilySnapshot,
    socks PerFamilyAtomic PerFamilySnapshot,
    tcp PerFamilyAtomic PerFamilySnapshot,
    utp PerFamilyAtomic PerFamilySnapshot
]);

#[derive(Debug)]
pub(crate) struct StreamConnector {
    pub(crate) webtorrent: Option<Arc<dyn WebTorrent>>,
    pub(crate) prefer_encryption: bool,
    pub(crate) force_encryption: bool,
    // Shared by magnet lookups and live torrents. A queue of silent peers
    // must not double the number of open sockets on a mobile device.
    pub(crate) handshake_retries: tokio::sync::Semaphore,
    proxy_config: Option<SocksProxyConfig>,
    enable_tcp: bool,
    bind_device: Option<BindDevice>,
    utp_socket: Option<Arc<librqbit_utp::UtpSocketUdp>>,
    stats: ConnectStatsAtomic,
    ipv4_only: bool,
}

impl StreamConnector {
    pub async fn new(config: StreamConnectorArgs) -> anyhow::Result<Self> {
        #[allow(clippy::single_match)]
        match (
            config.socks_proxy_config.is_some(),
            config.enable_tcp,
            config.utp_socket.is_some(),
        ) {
            (false, false, false) => {
                bail!("no way to connect to peers, enable TCP, uTP or socks proxy")
            }
            _ => {
                // TODO: maybe validate other combinations. For now there's no way to disable TCP
            }
        }

        Ok(Self {
            webtorrent: config.webtorrent,
            prefer_encryption: config.prefer_encryption,
            force_encryption: config.force_encryption,
            handshake_retries: tokio::sync::Semaphore::new(16),
            proxy_config: config.socks_proxy_config,
            enable_tcp: config.enable_tcp,
            utp_socket: config.utp_socket,
            bind_device: config.bind_device,
            stats: Default::default(),
            ipv4_only: config.ipv4_only,
        })
    }

    fn get_stat(&self, kind: ConnectionKind, is_v6: bool) -> &SingleStatAtomic {
        let stat = match kind {
            ConnectionKind::Tcp => &self.stats.tcp,
            ConnectionKind::Utp => &self.stats.utp,
            ConnectionKind::Socks => &self.stats.socks,
            ConnectionKind::WebRtc => &self.stats.webrtc,
        };
        if is_v6 { &stat.v6 } else { &stat.v4 }
    }

    async fn with_stat<R, E>(
        &self,
        kind: ConnectionKind,
        is_v6: bool,
        fut: impl Future<Output = std::result::Result<R, E>>,
    ) -> std::result::Result<R, E> {
        let stat = self.get_stat(kind, is_v6);
        stat.attempts(1);
        fut.await
            .inspect(|_| stat.successes(1))
            .inspect_err(|_| stat.errors(1))
    }

    async fn tcp_connect(
        &self,
        addr: SocketAddr,
    ) -> librqbit_dualstack_sockets::Result<tokio::net::TcpStream> {
        self.with_stat(
            ConnectionKind::Tcp,
            addr.is_ipv6(),
            librqbit_dualstack_sockets::tcp_connect(
                addr,
                ConnectOpts {
                    // Setting source port doesn't work with cloudflare warp on linux
                    // source_port: self.tcp_source_port,
                    source_port: None,
                    bind_device: self.bind_device.as_ref(),
                },
            ),
        )
        .await
    }

    pub fn stats(&self) -> &ConnectStatsAtomic {
        &self.stats
    }

    pub fn route(&self, info_hash: [u8; 20], addr: SocketAddr) -> Result<PeerRoute> {
        if addr.port() == 0 {
            return Err(Error::Anyhow(anyhow::anyhow!(
                "invalid peer address (port 0): {}",
                addr
            )));
        }

        if self.ipv4_only && addr.is_ipv6() {
            return Err(Error::Anyhow(anyhow::anyhow!(
                "ipv6 disabled, skipping connection to {}",
                addr
            )));
        }

        // A proxy is exclusive. No direct attempt may race it or retry around it.
        if self.proxy_config.is_some() {
            return Ok(PeerRoute::Single(ConnectionKind::Socks));
        }

        if let Some(adapter) = &self.webtorrent
            && let Some(stream) = adapter.take(info_hash, addr)
        {
            let stats = self.get_stat(ConnectionKind::WebRtc, addr.is_ipv6());
            stats.attempts(1);
            stats.successes(1);
            let (read, write) = tokio::io::split(stream);
            return Ok(PeerRoute::WebRtc((
                ConnectionKind::WebRtc,
                Box::new(read.into_vectored_compat()),
                Box::new(write),
            )));
        }

        match (self.enable_tcp, self.utp_socket.is_some()) {
            (true, true) => Ok(PeerRoute::TcpAndUtp),
            (true, false) => Ok(PeerRoute::Single(ConnectionKind::Tcp)),
            (false, true) => Ok(PeerRoute::Single(ConnectionKind::Utp)),
            (false, false) => Err(Error::ConnectDisabled),
        }
    }

    pub async fn connect(&self, kind: ConnectionKind, addr: SocketAddr) -> Result<PeerSocket> {
        if let Some(proxy) = &self.proxy_config {
            let (r, w) = self
                .with_stat(ConnectionKind::Socks, addr.is_ipv6(), proxy.connect(addr))
                .await?;
            debug!(?addr, "connected through SOCKS5");
            return Ok((
                ConnectionKind::Socks,
                Box::new(r.into_vectored_compat()),
                Box::new(w),
            ));
        }

        match kind {
            ConnectionKind::Tcp if self.enable_tcp => {
                let stream = self.tcp_connect(addr).await.map_err(Error::TcpConnect)?;
                // Handshakes and block requests are short, latency-sensitive writes.
                let _ = stream.set_nodelay(true);
                let (read, write) = stream.into_split();
                Ok((kind, Box::new(read), Box::new(write)))
            }
            ConnectionKind::Utp => {
                let socket = self.utp_socket.as_ref().ok_or(Error::UtpDisabled)?;
                let stream = self
                    .with_stat(kind, addr.is_ipv6(), socket.connect(addr))
                    .await
                    .map_err(Error::UtpConnect)?;
                let (read, write) = stream.split();
                Ok((kind, Box::new(read), Box::new(write)))
            }
            _ => Err(Error::ConnectDisabled),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_socks5() {
        let c = SocksProxyConfig::parse("socks5://myhost:1234").unwrap();
        assert_eq!(c.host, "myhost");
        assert_eq!(c.port, 1234);
        assert_eq!(c.username_password, None);
    }

    #[test]
    fn test_parse_socks5h() {
        let c = SocksProxyConfig::parse("socks5h://myhost:1234").unwrap();
        assert_eq!(c.host, "myhost");
        assert_eq!(c.port, 1234);
    }

    #[test]
    fn test_parse_with_password() {
        let c = SocksProxyConfig::parse("socks5h://user:pass@myhost:1234").unwrap();
        assert_eq!(c.host, "myhost");
        assert_eq!(c.port, 1234);
        assert_eq!(
            c.username_password,
            Some(("user".to_owned(), "pass".to_owned()))
        );
    }

    #[test]
    fn test_parse_rejects_other_schemes() {
        for url in [
            "http://myhost:1234",
            "socks4://myhost:1234",
            "socks4a://myhost:1234",
        ] {
            assert!(SocksProxyConfig::parse(url).is_err(), "should reject {url}");
        }
    }

    #[test]
    fn test_parse_rejects_garbage() {
        assert!(SocksProxyConfig::parse("not a url").is_err());
        assert!(SocksProxyConfig::parse("socks5://").is_err());
    }
}
