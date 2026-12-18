use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use anyhow::{Context, Result};
use axum_server::{Control, Handle, tls_rustls::RustlsConfig};
use tokio::{net::TcpListener, task::JoinSet};
use tracing::{info, warn};

use super::App;
use crate::VERSION;

struct Listener {
    tcp: TcpListener,
    addr: SocketAddr,
    tls: Option<RustlsConfig>,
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
        let mut http_port = args.port;
        for &ip in addresses {
            if !args.https_only {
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
            if let Some(config) = tls {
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
