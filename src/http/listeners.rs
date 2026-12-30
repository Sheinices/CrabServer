use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use anyhow::{Context, Result};
use axum::{
    Router,
    extract::{ConnectInfo, Request},
    middleware::AddExtension,
};
use axum_server::{
    Control, Handle,
    accept::Accept,
    service::MakeService,
    tls_rustls::{RustlsAcceptor, RustlsConfig},
};
use futures_util::future::BoxFuture;
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinSet,
    time::timeout,
};
use tokio_util::either::Either;
use tracing::{info, warn};

use super::App;
use crate::VERSION;

struct Listener {
    tcp: TcpListener,
    addr: SocketAddr,
    tls: Option<RustlsConfig>,
}

type Connected = AddExtension<Router, ConnectInfo<SocketAddr>>;
type SecureStream = <RustlsAcceptor as Accept<TcpStream, ()>>::Stream;

/// Select the router once per TCP connection, before parsing any HTTP headers.
/// A failed TLS handshake must never fall back to cleartext.
#[derive(Clone)]
struct PlayerPort {
    tls: RustlsAcceptor,
    plain: Router,
}

impl Accept<TcpStream, Connected> for PlayerPort {
    type Stream = Either<SecureStream, TcpStream>;
    type Service = Connected;
    type Future = BoxFuture<'static, io::Result<(Self::Stream, Connected)>>;

    fn accept(&self, stream: TcpStream, secure: Connected) -> Self::Future {
        let tls = self.tls.clone();
        let plain = self.plain.clone();
        Box::pin(async move {
            let mut first = [0];
            if timeout(Duration::from_secs(5), stream.peek(&mut first)).await?? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            if first[0].is_ascii_uppercase() {
                let peer = stream.peer_addr()?;
                let mut factory = plain.into_make_service_with_connect_info::<SocketAddr>();
                let Ok(service) =
                    MakeService::<SocketAddr, Request>::make_service(&mut factory, peer).await;
                Ok((Either::Right(stream), service))
            } else {
                let (stream, _) = tls.accept(stream, ()).await?;
                Ok((Either::Left(stream), secure))
            }
        })
    }
}

pub(super) struct Bound {
    pub http_port: u16,
    pub addresses: Vec<IpAddr>,
}

pub struct Servers {
    pub tasks: JoinSet<std::io::Result<()>>,
    pub control: Control,
    pub console: String,
    pub http_port: u16,
}

impl Servers {
    pub async fn start(app: &App) -> Result<Self> {
        let args = &app.library.args;
        let addresses = &app.addresses;
        let tls = if args.ssl {
            Some(super::tls::start(app).await?)
        } else {
            None
        };
        let mut endpoints = Vec::new();
        let mut active = Vec::new();
        let shared = !args.http_players.is_empty();
        let mut http_port = if shared { args.sslport } else { args.port };
        for &ip in addresses {
            if !args.https_only && !shared {
                let plain = match bind(ip, http_port, None).await {
                    Ok(listener) => listener,
                    Err(error) if args.automatic_lan && !ip.is_loopback() && !active.is_empty() => {
                        warn!(
                            "Не удалось открыть {ip}:{http_port} ({error:#}). Доступ только с этого компьютера. Проверьте сеть или выберите другой порт."
                        );
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                // If port 0 was requested, use the same assigned port for LAN.
                http_port = plain.addr.port();
                endpoints.push(plain);
            }
            if let Some(tls) = &tls {
                endpoints.push(bind(ip, args.sslport, Some(tls.clone())).await?);
            }
            active.push(ip);
        }
        let _ = app.bound.set(Bound {
            http_port,
            addresses: active,
        });
        let control = Control::new();
        let mut tasks = JoinSet::new();
        let mut console = None;
        if args.player_access() && args.ip.is_empty() && addresses.iter().all(IpAddr::is_loopback) {
            warn!(
                "Нет адреса домашней сети. Для подключения телевизора укажите --ip с адресом этого компьютера."
            );
        }
        for endpoint in endpoints {
            let Listener { tcp, mut addr, tls } = endpoint;
            let secure = tls.is_some();
            let scheme = if secure { "https" } else { "http" };
            info!("{VERSION} listening on {scheme}://{addr}");
            if !addr.ip().is_loopback() && !args.httpauth {
                warn!(
                    "Другие устройства могут подключиться без пароля. Для доступа только с этого компьютера используйте --ip 127.0.0.1"
                );
            }
            if args.player_access()
                && !addr.ip().is_loopback()
                && !addr.ip().is_unspecified()
                && (!args.force_https || secure)
            {
                let scheme = if app.lan_guest_players() {
                    "http"
                } else {
                    scheme
                };
                info!("Адрес для PRISMA, Lampa, VoKino и других плееров · {scheme}://{addr}");
            }
            if addr.ip().is_unspecified() {
                addr.set_ip(Ipv4Addr::LOCALHOST.into());
            }
            if console.is_none() && (!args.force_https || secure) {
                console = Some(format!("{scheme}://{addr}/"));
            }
            let router = if secure {
                app.tls_router()
            } else {
                app.router()
            };
            let service = router.into_make_service_with_connect_info::<SocketAddr>();
            let handle = Handle::with_control(control.clone());
            let timeout = Duration::from_secs(12);
            let listener = tcp.into_std()?;
            if shared {
                let config = tls.context("--http-players requires TLS")?;
                warn!("HTTP player access on {addr} is unencrypted for the configured networks");
                let server = axum_server::from_tcp(listener)?
                    .acceptor(PlayerPort {
                        tls: RustlsAcceptor::new(config),
                        plain: app.router(),
                    })
                    .handle(handle)
                    .first_request_timeout(timeout);
                tasks.spawn(server.serve(service));
            } else if let Some(config) = tls {
                let server = axum_server::from_tcp_rustls(listener, config)?
                    .handle(handle)
                    .first_request_timeout(timeout);
                tasks.spawn(server.serve(service));
            } else {
                let server = axum_server::from_tcp(listener)?
                    .handle(handle)
                    .first_request_timeout(timeout);
                tasks.spawn(server.serve(service));
            }
        }
        Ok(Self {
            tasks,
            control,
            console: console.context("no enabled listeners")?,
            http_port,
        })
    }
}

async fn bind(ip: IpAddr, port: u16, tls: Option<RustlsConfig>) -> Result<Listener> {
    let addr = SocketAddr::new(ip, port);
    let tcp = TcpListener::bind(addr)
        .await
        .with_context(|| format!("bind {addr}"))?;
    Ok(Listener {
        addr: tcp.local_addr()?,
        tcp,
        tls,
    })
}
