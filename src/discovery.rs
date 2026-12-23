//! Optional, LAN-only announcements. Settings changes withdraw old records
//! before publishing a new name. Direct connections never depend on discovery.

mod ssdp;

use std::{
    collections::{BTreeMap, HashMap},
    net::IpAddr,
    sync::Arc,
    time::Duration,
};

use anyhow::Result;
use mdns_sd::{IfKind, IfPredicate, ServiceDaemon, ServiceInfo};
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
    bonjour: Option<Mdns>,
}

#[derive(Clone, PartialEq, Eq)]
struct Mdns {
    hostname: String,
    interfaces: Vec<String>,
}

impl Announcements {
    fn new(args: &Args, settings: &Settings) -> Self {
        Self {
            name: settings.friendly_name.clone(),
            dlna: settings.enable_dlna
                && (!args.httpauth || args.public_media)
                && !args.https_only
                && (!args.force_https || args.http_media),
            bonjour: settings.enable_bonjour.then(|| Mdns {
                hostname: args
                    .mdns_hostname
                    .as_ref()
                    .unwrap_or(&settings.mdns_hostname)
                    .clone(),
                interfaces: if args.mdns_interfaces.is_empty() {
                    settings.mdns_interfaces.clone()
                } else {
                    args.mdns_interfaces.clone()
                },
            }),
        }
    }
}

fn lan_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_unique_local(),
    }
}

fn addresses(bound: &[IpAddr]) -> Vec<IpAddr> {
    let mut list = Vec::new();
    for mut addr in bound.iter().copied() {
        if addr.is_ipv4() && addr.is_unspecified() {
            let Some(ip) = lan_address() else { continue };
            addr = ip;
        }
        if lan_ip(addr) && !list.contains(&addr) {
            list.push(addr);
        }
    }
    list
}

// Selecting an interface only narrows discovery. Never open a listener or
// advertise an address that the HTTP server does not actually serve.
fn served(bound: &[IpAddr], addr: IpAddr) -> bool {
    lan_ip(addr)
        && bound
            .iter()
            .any(|ip| *ip == addr || (ip.is_unspecified() && ip.is_ipv4() == addr.is_ipv4()))
}

pub(crate) fn interfaces(bound: &[IpAddr]) -> std::io::Result<BTreeMap<String, Vec<IpAddr>>> {
    let mut available = BTreeMap::<String, Vec<IpAddr>>::new();
    for interface in if_addrs::get_if_addrs()? {
        let ip = interface.ip();
        if interface.is_oper_up() && !interface.is_p2p() && served(bound, ip) {
            available.entry(interface.name).or_default().push(ip);
        }
    }
    Ok(available)
}

pub(crate) fn default_hostname(instance: uuid::Uuid) -> String {
    format!("crabserver-{}", &instance.simple().to_string()[..8])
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
    let addrs = addresses(&bound);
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
        let bonjour = options.bonjour.as_ref().and_then(|mdns| {
            let listeners = if mdns.interfaces.is_empty() {
                &addrs
            } else {
                &bound
            };
            if !listeners
                .iter()
                .any(|ip| ip.is_unspecified() || lan_ip(*ip))
            {
                warn!("No LAN listener for Bonjour. Use --lan or --ip");
                return None;
            }
            match Bonjour::start(&library, http_port, listeners, &options.name, mdns) {
                Ok(daemon) => Some(daemon),
                Err(error) => {
                    warn!(%error, "Bonjour unavailable");
                    None
                }
            }
        });
        if addrs.is_empty() && options.dlna {
            warn!("No LAN listener for DLNA. Use --lan or --ip");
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
    fn start(
        library: &Library,
        http: u16,
        listeners: &[IpAddr],
        name: &str,
        mdns: &Mdns,
    ) -> Result<Self> {
        if !mdns.interfaces.is_empty() {
            let available = interfaces(listeners)?;
            for name in &mdns.interfaces {
                if !available.contains_key(name) {
                    warn!(interface = %name, "No active LAN listener on this Bonjour interface");
                }
            }
        }
        let selector = mdns.selector(listeners);
        let records = mdns.records(&library.args, library.instance, http, name, &selector)?;
        let mut sender = Self {
            daemon: ServiceDaemon::new()?,
            registered: Vec::new(),
        };
        sender.daemon.disable_interface(IfKind::All)?;
        sender.daemon.enable_interface(selector)?;
        for info in records {
            let full_name = info.get_fullname().to_owned();
            sender.daemon.register(info)?;
            sender.registered.push(full_name);
        }
        Ok(sender)
    }
}

impl Mdns {
    fn allows(&self, listeners: &[IpAddr], name: &str, ip: IpAddr) -> bool {
        (self.interfaces.is_empty() || self.interfaces.iter().any(|iface| iface == name))
            && served(listeners, ip)
    }

    fn selector(&self, listeners: &[IpAddr]) -> IfKind {
        let bound = listeners.to_vec();
        let mdns = self.clone();
        IfKind::Predicate(IfPredicate::new(move |interface| {
            mdns.allows(&bound, &interface.name, interface.ip())
        }))
    }

    fn records(
        &self,
        args: &Args,
        instance: uuid::Uuid,
        http: u16,
        name: &str,
        selector: &IfKind,
    ) -> Result<Vec<ServiceInfo>> {
        let label = name.trim().replace('.', "-");
        let label = &label[..label.floor_char_boundary(63)];
        let hostname = if self.hostname.is_empty() {
            default_hostname(instance)
        } else {
            self.hostname.clone()
        };
        let host = format!("{hostname}.local.");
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
        let mut records = Vec::with_capacity(services.len());
        for (domain, port) in services {
            // Apply the same restriction when addresses change (e.g. DHCP).
            let mut info =
                ServiceInfo::new(domain, label, &host, (), port, txt.clone())?.enable_addr_auto();
            info.set_interfaces(vec![selector.clone()]);
            records.push(info);
        }
        Ok(records)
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

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn bonjour_records_keep_player_service_types_and_the_correct_ports() -> Result<()> {
        let instance = uuid::Uuid::nil();
        let mut args = Args::parse_from(["test"]);
        let mut mdns = Mdns {
            hostname: String::new(),
            interfaces: Vec::new(),
        };
        let selector = mdns.selector(&[[192, 168, 1, 21].into()]);
        let records = mdns.records(&args, instance, 8090, "Home", &selector)?;
        assert_eq!(records.len(), 3);
        assert_eq!(records[0].get_fullname(), "Home._crabserver._tcp.local.");
        assert_eq!(records[1].get_type(), "_torrserver._tcp.local.");
        assert_eq!(records[2].get_type(), "_http._tcp.local.");
        for record in records {
            assert_eq!(record.get_hostname(), "crabserver-00000000.local.");
            assert_eq!(record.get_port(), 8090);
            assert!(record.is_addr_auto());
        }

        args.ssl = true;
        args.https_only = true;
        args.sslport = 8443;
        mdns.hostname = "cinema".into();
        let records = mdns.records(&args, instance, 8090, "Home", &selector)?;
        assert_eq!(records.len(), 3);
        assert_eq!(records[2].get_type(), "_https._tcp.local.");
        for record in records {
            assert_eq!(record.get_hostname(), "cinema.local.");
            assert_eq!(record.get_port(), 8443);
            assert_eq!(record.get_property_val_str("https"), Some("8443"));
        }
        Ok(())
    }

    #[test]
    fn bonjour_only_announces_lan_addresses_on_selected_listeners() {
        let wifi = IpAddr::from([192, 168, 1, 21]);
        let wired = IpAddr::from([10, 0, 0, 2]);
        let changed = IpAddr::from([192, 168, 1, 22]);
        let v6 = "fd00::1".parse().unwrap();
        let all_v4 = [IpAddr::from([0, 0, 0, 0])];
        let all_v6 = [IpAddr::from([0_u16; 8])];
        let mdns = Mdns {
            hostname: "cinema".into(),
            interfaces: vec!["en0".into(), "eth0".into()],
        };
        assert!(mdns.allows(&[wifi, wired], "en0", wifi));
        assert!(mdns.allows(&[wifi, wired], "eth0", wired));
        assert!(!mdns.allows(&[wifi, wired], "en1", wifi));
        assert!(!mdns.allows(&[wifi], "eth0", wired));
        assert!(!mdns.allows(&[wifi], "en0", changed));
        assert!(mdns.allows(&all_v4, "en0", changed));
        assert!(!mdns.allows(&all_v4, "en1", changed));
        assert!(!mdns.allows(&all_v4, "en0", v6));
        assert!(!mdns.allows(&all_v6, "en0", wifi));
        assert!(mdns.allows(&all_v6, "en0", v6));
        assert!(!mdns.allows(&all_v4, "en0", [127, 0, 0, 1].into()));
        assert!(!mdns.allows(&all_v4, "en0", [203, 0, 113, 1].into()));
    }

    #[test]
    fn bonjour_overrides_are_independent_and_do_not_enable_discovery() {
        let mut settings = Settings {
            friendly_name: "Living Room".into(),
            mdns_hostname: "cinema".into(),
            mdns_interfaces: vec!["en0".into()],
            ..Settings::default()
        };
        let args = Args::parse_from(["test", "--mdns-hostname", "TV.local"]);
        assert!(Announcements::new(&args, &settings).bonjour.is_none());
        settings.enable_bonjour = true;
        let options = Announcements::new(&args, &settings);
        assert_eq!(options.name, "Living Room");
        assert!(!options.dlna);
        let mdns = options.bonjour.unwrap();
        assert_eq!(mdns.hostname, "tv");
        assert_eq!(mdns.interfaces, ["en0"]);

        let args = Args::parse_from([
            "test",
            "--mdns-interface",
            "en1,eth0",
            "--mdns-interface",
            "Local Area Connection",
        ]);
        let mdns = Announcements::new(&args, &settings).bonjour.unwrap();
        assert_eq!(mdns.hostname, "cinema");
        assert_eq!(mdns.interfaces, ["en1", "eth0", "Local Area Connection"]);
    }
}
