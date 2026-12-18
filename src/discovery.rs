//! Optional, LAN-only announcements. Settings changes withdraw old records
//! before publishing a new name. Direct connections never depend on discovery.

mod ssdp;

use std::{collections::HashMap, net::IpAddr, sync::Arc, time::Duration};

use anyhow::Result;
use mdns_sd::{IfKind, ServiceDaemon, ServiceInfo};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::{
    config::{Args, Settings, lan_address},
    library::Library,
};

pub const DEVICE: &str = "urn:schemas-upnp-org:device:MediaServer:1";
pub const DIRECTORY: &str = "urn:schemas-upnp-org:service:ContentDirectory:1";
pub const CONNECTION: &str = "urn:schemas-upnp-org:service:ConnectionManager:1";

#[derive(PartialEq, Eq)]
struct Announcements {
    name: String,
    dlna: bool,
    bonjour: bool,
}

impl Announcements {
    fn new(args: &Args, settings: &Settings) -> Self {
        Self {
            name: settings.friendly_name.clone(),
            dlna: settings.enable_dlna
                && (!args.httpauth || args.public_media)
                && !args.https_only
                && (!args.force_https || args.http_media),
            bonjour: settings.enable_bonjour,
        }
    }
}

fn addresses(bound: Vec<IpAddr>) -> Vec<IpAddr> {
    let mut list = Vec::new();
    for mut addr in bound {
        if addr.is_unspecified() {
            let Some(ip) = lan_address() else { continue };
            addr = ip;
        }
        let private = match addr {
            IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
            IpAddr::V6(v6) => v6.is_unique_local(),
        };
        if private && !list.contains(&addr) {
            list.push(addr);
        }
    }
    list
}

pub async fn run(library: Arc<Library>, http_port: u16, stop: CancellationToken) {
    let bound = library.args.bind_addresses();
    run_bound(library, http_port, stop, bound).await;
}

pub(crate) async fn run_bound(
    library: Arc<Library>,
    http_port: u16,
    stop: CancellationToken,
    bound: Vec<IpAddr>,
) {
    let args = &library.args;
    if args.offline {
        return;
    }
    let addrs = addresses(bound);
    let mut settings = library.subscribe();
    loop {
        let options = Announcements::new(args, &settings.borrow_and_update());
        let cancel = stop.child_token();
        let mut tasks = JoinSet::new();
        if options.dlna {
            for addr in &addrs {
                if let IpAddr::V4(ip) = addr {
                    tasks.spawn(ssdp::serve(
                        *ip,
                        http_port,
                        library.instance,
                        cancel.clone(),
                    ));
                }
            }
        }
        let bonjour = if options.bonjour && !addrs.is_empty() {
            match Bonjour::start(&library, http_port, &addrs, &options.name) {
                Ok(daemon) => Some(daemon),
                Err(error) => {
                    warn!(%error, "Bonjour unavailable");
                    None
                }
            }
        } else {
            None
        };
        if addrs.is_empty() && (options.bonjour || options.dlna) {
            warn!("No LAN listener for discovery. Use --lan or --ip");
        }
        loop {
            tokio::select! {
                _ = stop.cancelled() => break,
                result = settings.changed() => {
                    if result.is_err() || options != Announcements::new(args, &settings.borrow_and_update()) {
                        break;
                    }
                }
                Some(task) = tasks.join_next(), if !tasks.is_empty() => {
                    match task {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => warn!(%error, "SSDP unavailable"),
                        Err(error) => warn!(%error, "SSDP task failed"),
                    }
                }
            }
        }
        cancel.cancel();
        if let Some(daemon) = bonjour {
            let _ = tokio::task::spawn_blocking(move || drop(daemon)).await;
        }
        while tasks.join_next().await.is_some() {}
        if stop.is_cancelled() {
            break;
        }
    }
}

struct Bonjour {
    daemon: ServiceDaemon,
    registered: Vec<String>,
}

impl Bonjour {
    fn start(library: &Library, http: u16, ips: &[IpAddr], name: &str) -> Result<Self> {
        let args = &library.args;
        let mut sender = Self {
            daemon: ServiceDaemon::new()?,
            registered: Vec::new(),
        };
        sender.daemon.disable_interface(IfKind::All)?;
        for &ip in ips {
            sender.daemon.enable_interface(IfKind::Addr(ip))?;
        }
        let label = name.trim().replace('.', "-");
        let label = &label[..label.floor_char_boundary(63)];
        let host = format!(
            "crabserver-{}.local.",
            &library.instance.simple().to_string()[..8]
        );
        let mut txt = HashMap::from([
            ("version".to_owned(), env!("CARGO_PKG_VERSION").to_owned()),
            ("path".to_owned(), "/".to_owned()),
            ("server".to_owned(), crate::VERSION.to_owned()),
        ]);
        if args.ssl {
            txt.insert("https".to_owned(), args.sslport.to_string());
        }
        let https_panel = args.https_only || !args.http_players.is_empty();
        let main = if https_panel { args.sslport } else { http };
        // Older players browse the TorrServer service type, even for compatible servers.
        let mut services = vec![
            ("_crabserver._tcp.local.", main),
            ("_torrserver._tcp.local.", main),
        ];
        if !https_panel {
            services.push(("_http._tcp.local.", http));
        }
        if args.ssl {
            services.push(("_https._tcp.local.", args.sslport));
        }
        for (domain, port) in services {
            let info = ServiceInfo::new(domain, label, &host, ips, port, txt.clone())?;
            let full_name = info.get_fullname().to_owned();
            sender.daemon.register(info)?;
            sender.registered.push(full_name);
        }
        Ok(sender)
    }
}

impl Drop for Bonjour {
    fn drop(&mut self) {
        let wait = Duration::from_millis(250);
        for service in &self.registered {
            if let Ok(receiver) = self.daemon.unregister(service) {
                let _ = receiver.recv_timeout(wait);
            }
        }
        if let Ok(receiver) = self.daemon.shutdown() {
            let _ = receiver.recv_timeout(wait);
        }
    }
}
