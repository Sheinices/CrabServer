use std::{
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    time::Duration,
};

use anyhow::{Result, ensure};
use clap::{CommandFactory, FromArgMatches, Parser, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MIB: u64 = 1024 * 1024;
pub const MAX_META: usize = if crate::ROUTER_LITE { 1 } else { 8 } * MIB as usize;
pub(crate) const MAX_ACTIVE_TORRENTS: usize = 64;
pub(crate) const MAX_TRACKERS: usize = if crate::ROUTER_LITE { 8 } else { 64 };
pub const LITE_CACHE_MIB: u32 = 8;
const LITE_ACTIVE_TORRENTS: usize = 2;
pub const LITE_READERS: u16 = 2;
pub const LITE_PEERS: usize = 6;

const CLI_VERSION: &str = if crate::ROUTER_LITE {
    concat!(env!("CARGO_PKG_VERSION"), "-lite")
} else {
    env!("CARGO_PKG_VERSION")
};

// HTTP and UDP work without first fetching a list. WebTorrent and local
// hosts have separate access controls.
const DEFAULT_TRACKERS: &[&str] = &[
    "http://retracker.local/announce",
    "http://bt4.t-ru.org/ann?magnet",
    "http://retracker.mgts.by:80/announce",
    "http://tracker.city9x.com:2710/announce",
    "http://tracker.electro-torrent.pl:80/announce",
    "http://tracker.internetwarriors.net:1337/announce",
    "http://tracker2.itzmx.com:6961/announce",
    "udp://opentor.org:2710",
    "udp://public.popcorn-tracker.org:6969/announce",
    "udp://tracker.opentrackr.org:1337/announce",
    "http://bt.svao-ix.ru/announce",
    "udp://explodie.org:6969/announce",
    "wss://tracker.btorrent.xyz",
    "wss://tracker.openwebtorrent.com",
    "udp://open.stealth.si:80/announce",
];

/// A bot token must never appear in debug output, including Args dumps.
#[derive(Clone)]
pub struct TelegramToken(pub(crate) String);

impl std::fmt::Debug for TelegramToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<hidden>")
    }
}

impl std::str::FromStr for TelegramToken {
    type Err = std::convert::Infallible;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(Self(value.to_owned()))
    }
}

/// Limits supplied by the embedding application. They survive HTTP settings
/// changes and resets, but never affect the standalone CLI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Embedded {
    pub no_upload: bool,
    pub max_disk_mib: Option<u32>,
}

#[derive(Clone)]
pub(crate) struct EmbeddedAccount(pub String, pub String);

impl std::fmt::Debug for EmbeddedAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<hidden>")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum LanGuests {
    /// Allow the player API over HTTP only.
    Players,
    /// Also let visitors browse the HTTPS library with viewer permissions.
    Open,
}

#[derive(Clone, Debug, Parser)]
#[command(name = "CrabServer", version = CLI_VERSION, about)]
pub struct Args {
    #[arg(skip)]
    pub embedded: Option<Embedded>,

    #[arg(skip)]
    pub(crate) embedded_account: Option<EmbeddedAccount>,

    #[arg(skip)]
    pub ffprobe_path: Option<PathBuf>,

    /// HTTP port. Zero asks the OS for an available port.
    #[arg(short, long, env = "CRAB_PORT", default_value_t = 8090)]
    pub port: u16,

    /// HTTP bind address. Use 127.0.0.1 for this computer only. Repeat for several interfaces.
    #[arg(short, long, env = "CRAB_IP", value_delimiter = ',')]
    pub ip: Vec<IpAddr>,

    /// Hostname advertised by Bonjour, with or without .local.
    #[arg(long, env = "CRAB_MDNS_HOSTNAME", value_parser = parse_mdns_hostname)]
    pub mdns_hostname: Option<String>,

    /// Restrict Bonjour to these interfaces. Repeat for multiple networks.
    #[arg(
        long = "mdns-interface",
        env = "CRAB_MDNS_INTERFACE",
        value_name = "IFACE",
        value_delimiter = ',',
        value_parser = parse_mdns_interface
    )]
    pub mdns_interfaces: Vec<String>,

    /// Listen on loopback and the private LAN for web players. Default on desktop.
    #[arg(long, env = "CRAB_LAN")]
    pub lan: bool,

    /// A desktop's second listener is optional. Explicit bind requests must succeed.
    #[arg(skip)]
    pub automatic_lan: bool,

    /// Set only by the CLI. Embedded hosts manage their own application updates.
    #[arg(skip)]
    pub standalone: Option<bool>,

    /// Hide the release checker and prevent panel-initiated updates.
    #[arg(long, env = "CRAB_DISABLE_UPDATES")]
    pub disable_updates: bool,

    /// Restrict web players to these HTTP(S) origins and the sites listed in WAF.
    #[arg(
        long = "player-origin",
        env = "CRAB_PLAYER_ORIGIN",
        value_delimiter = ',',
        value_parser = parse_player_origin,
        value_name = "ORIGIN"
    )]
    pub player_origins: Vec<String>,

    /// Legacy LAN switch, also used by embedded clients to opt in to web playback.
    #[arg(long, env = "CRAB_PRISMA", hide = true)]
    pub prisma: bool,

    /// Prefix /echo with the 1.2 API marker for legacy players that omit Origin and Referer.
    #[arg(long, env = "CRAB_COMPAT_ECHO")]
    pub compat_echo: bool,

    /// Allow the Media Station X web client to read the TV catalog and play library files.
    #[arg(long, env = "CRAB_MSX")]
    pub msx: bool,

    /// Allow the MSX metadata proxy to contact this specific HTTPS origin. Repeatable.
    #[arg(
        long,
        env = "CRAB_MSX_PROXY_ORIGIN",
        value_delimiter = ',',
        requires = "msx"
    )]
    pub msx_proxy_origin: Vec<url::Url>,

    /// Publish this media directory read-only under /files/ and in the MSX catalog.
    #[cfg(feature = "msx-files")]
    #[arg(long, env = "CRAB_MSX_FILES", value_name = "DIRECTORY")]
    pub msx_files: Option<PathBuf>,

    /// Serve HLS via FFmpeg and ffprobe (libx264 and AAC).
    #[arg(long, env = "CRAB_HLS")]
    pub hls: bool,

    /// Serve HLS via the native Rust GStreamer worker.
    #[arg(long, alias = "gstreamer", env = "CRAB_GST")]
    pub gst: bool,

    /// Location of crabserver-gst. Defaults to the server's own directory.
    #[arg(long, env = "CRAB_GST_WORKER")]
    pub gst_worker: Option<PathBuf>,

    /// Enable TLS, normally on a separate port.
    #[arg(long, env = "CRAB_SSL")]
    pub ssl: bool,

    /// HTTPS port.
    #[arg(long, env = "CRAB_SSLPORT", default_value_t = 8091, value_parser = clap::value_parser!(u16).range(1..))]
    pub sslport: u16,

    /// TLS certificate chain in PEM format. Defaults to a local self-signed certificate.
    #[arg(long, requires_all = ["ssl", "sslkey"])]
    pub sslcert: Option<PathBuf>,

    /// Private key in PEM format.
    #[arg(long, requires_all = ["ssl", "sslcert"])]
    pub sslkey: Option<PathBuf>,

    /// Renew the local self-signed certificate and reload external TLS files automatically.
    #[arg(
        long,
        env = "CRAB_AUTO_RELOAD_CERTS",
        requires = "ssl",
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        require_equals = true,
        default_value_t = true,
        default_missing_value = "true"
    )]
    pub auto_reload_certs: bool,

    /// Redirect HTTP to HTTPS.
    #[arg(long, requires = "ssl", conflicts_with = "https_only")]
    pub force_https: bool,

    /// Keep plain HTTP for media and playlist URLs when redirecting the management API.
    #[arg(long, requires = "force_https")]
    pub http_media: bool,

    /// Disable the plain HTTP listener.
    #[arg(long, requires = "ssl")]
    pub https_only: bool,

    /// Also accept authenticated player HTTP on the TLS port from these IPs or networks.
    #[arg(
        long,
        requires_all = ["ssl", "httpauth"],
        conflicts_with_all = ["https_only", "force_https", "trusted_proxy", "public_media"],
        value_delimiter = ',',
        value_name = "IP_OR_CIDR",
        value_parser = player_network
    )]
    pub http_players: Vec<ipnet::IpNet>,

    /// Allow password-free playback from the specified private IPv4 player networks.
    #[arg(long, requires_all = ["lan", "http_players"])]
    pub lan_guests: Option<LanGuests>,

    /// Directory for CrabServer data and accs.db.
    #[arg(short = 'd', long, env = "CRAB_PATH", default_value = "data")]
    pub path: PathBuf,

    /// Require a sign-in or a player credential from accs.db.
    #[arg(short = 'a', long, env = "CRAB_HTTPAUTH")]
    pub httpauth: bool,

    /// Create Lite credentials in a new or empty data directory, then exit.
    #[cfg(feature = "router-lite")]
    #[arg(long, exclusive = true, value_name = "DIRECTORY")]
    pub init_lite: Option<PathBuf>,

    /// Hash a password from standard input with Argon2id and exit.
    #[arg(long, exclusive = true)]
    pub hash_password: bool,

    /// Serve only the saved library, without writing the database.
    #[arg(short = 'r', long)]
    pub rdb: bool,

    /// Enable read-only WebDAV under /dav.
    #[arg(long, env = "CRAB_WEBDAV")]
    pub webdav: bool,

    /// Mount the read-only library in an empty directory on Linux or macOS.
    #[arg(
        short = 'f',
        long = "fuse",
        alias = "fusepath",
        env = "CRAB_FUSE",
        value_name = "DIR"
    )]
    pub fuse: Option<PathBuf>,

    /// Enable Telegram for private chats listed in tg.cfg. Prefer the environment or a token file.
    #[arg(short = 'T', long, env = "CRAB_TELEGRAM_TOKEN", hide_env_values = true)]
    pub tgtoken: Option<TelegramToken>,

    /// Read the Telegram bot token from a file instead of the command line.
    #[arg(long, env = "CRAB_TELEGRAM_TOKEN_FILE", conflicts_with = "tgtoken")]
    pub tg_token_file: Option<PathBuf>,

    /// Import a stopped TorrServer data directory or config.db into --path, then exit.
    #[arg(long, value_name = "SOURCE", conflicts_with = "rdb")]
    pub import_torrserver: Option<PathBuf>,

    /// Reset custom IP and referer filters in a stopped CrabServer, then exit.
    #[arg(long, conflicts_with_all = ["rdb", "import_torrserver"])]
    pub reset_waf: bool,

    /// Import new .torrent files from this directory.
    #[arg(short = 't', long)]
    pub torrentsdir: Option<PathBuf>,

    /// Maximum allowed size of a playable file in bytes (0 = unlimited).
    #[arg(short = 'm', long, default_value_t = 0)]
    pub maxsize: u64,

    /// Bind the BitTorrent socket to this address, e.g. 0.0.0.0:42069.
    #[arg(long)]
    pub torrentaddr: Option<SocketAddr>,

    /// SOCKS5 proxy URL for outgoing peer connections.
    #[arg(long, env = "CRAB_PROXY_URL", hide_env_values = true)]
    pub proxyurl: Option<String>,

    /// Total budget for all in-memory piece caches, in MiB.
    #[arg(
        long,
        env = "CRAB_MEMORY_MIB",
        default_value_t = if crate::ROUTER_LITE { LITE_CACHE_MIB } else { 256 },
        value_parser = clap::value_parser!(u32).range(1..=32768)
    )]
    pub memory_mib: u32,

    /// Concurrent foreground torrent reads across all players, including parallel ranges.
    #[arg(
        long,
        env = "CRAB_MAX_READERS",
        default_value_t = if crate::ROUTER_LITE { LITE_READERS } else { 16 },
        value_parser = clap::value_parser!(u16).range(1..=128)
    )]
    pub max_readers: u16,

    /// Allow direct .torrent URLs and explicit peers on private networks.
    #[arg(long)]
    pub allow_local_sources: bool,

    /// Disable DHT, PEX, trackers and LAN discovery. Use --peer for a local seed.
    #[arg(long)]
    pub offline: bool,

    /// Override the default DHT bootstrap nodes with HOST:PORT entries. Repeatable.
    #[arg(long, conflicts_with = "offline", value_name = "HOST:PORT")]
    pub dht_bootstrap: Vec<String>,

    /// Initial peer, primarily for private swarms. May be repeated.
    #[arg(long)]
    pub peer: Vec<SocketAddr>,

    /// External base URL for links in playlists, e.g. https://media.example.org.
    #[arg(long, env = "CRAB_PUBLIC_URL")]
    pub public_url: Option<url::Url>,

    /// Accept X-Real-IP only from this exact reverse proxy address. Requires authentication.
    #[arg(long, env = "CRAB_TRUSTED_PROXY", requires = "httpauth")]
    pub trusted_proxy: Option<IpAddr>,

    /// Additional web origins allowed to call the API. Repeatable, '*' allows any origin.
    #[arg(long, env = "CRAB_ORIGIN", value_delimiter = ',')]
    pub origin: Vec<String>,

    /// Allow unauthenticated media links for torrents already in the library.
    #[arg(long)]
    pub public_media: bool,

    /// Allow unauthenticated searches.
    #[arg(short = 's', long)]
    pub searchwa: bool,

    /// Open the local web interface after startup.
    #[arg(short = 'u', long)]
    pub ui: bool,
}

impl Args {
    pub(crate) fn apply_router_limits(&mut self) {
        if crate::ROUTER_LITE {
            self.httpauth = true;
            self.memory_mib = self.memory_mib.min(LITE_CACHE_MIB);
            self.max_readers = self.max_readers.min(LITE_READERS);
        }
    }

    /// Keep a host-provided account in memory, outside accs.db and command-line arguments.
    pub fn set_embedded_account(&mut self, user: &str, password: &str) -> Result<()> {
        ensure!(self.embedded.is_some(), "embedded server required");
        ensure!(
            !user.is_empty() && !user.contains(':') && !password.is_empty(),
            "invalid account"
        );
        self.embedded_account = Some(EmbeddedAccount(user.to_owned(), password.to_owned()));
        self.httpauth = true;
        Ok(())
    }

    /// Loopback-only defaults for an embedded server. Do not inherit a
    /// parent application's CRAB_* environment or command-line arguments.
    pub fn local(port: u16, path: impl Into<PathBuf>) -> Result<Self> {
        let matches = Self::command()
            .mut_args(|arg| arg.env(None))
            .try_get_matches_from(["CrabServer"])?;
        let mut args = Self::from_arg_matches(&matches)?;
        args.ip = vec![IpAddr::from([127, 0, 0, 1])];
        args.port = port;
        args.path = path.into();
        Ok(args)
    }

    pub(crate) fn validate_media(&self) -> Result<()> {
        // Compose explicitly sets disabled options to "false". clap counts
        // these as present for conflicts_with, so check the parsed values.
        ensure!(!(self.gst && self.hls), "choose either --gst or --hls");
        ensure!(
            self.gst || self.gst_worker.is_none(),
            "--gst-worker requires --gst"
        );
        Ok(())
    }

    pub fn player_access(&self) -> bool {
        self.lan || self.prisma
    }

    pub fn bind_addresses(&self) -> Vec<IpAddr> {
        if !self.ip.is_empty() {
            return self.ip.clone();
        }
        let mut addresses = vec![IpAddr::from([127, 0, 0, 1])];
        if self.automatic_lan {
            addresses.extend(desktop_address());
        } else if self.player_access() {
            addresses.extend(lan_address());
        }
        addresses
    }
}

fn parse_mdns_hostname(value: &str) -> Result<String, &'static str> {
    let value = value.trim().to_ascii_lowercase();
    let label = value
        .strip_suffix(".local.")
        .or_else(|| value.strip_suffix(".local"))
        .unwrap_or(&value);
    if !(1..=63).contains(&label.len())
        || label.starts_with('-')
        || label.ends_with('-')
        || !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err("invalid mDNS hostname: use a single label with letters, digits and hyphens");
    }
    Ok(label.to_owned())
}

fn parse_mdns_interface(value: &str) -> Result<String, &'static str> {
    let name = value.trim();
    if name.is_empty() || name.len() > 256 || name.contains(',') || name.contains(char::is_control)
    {
        return Err("invalid mDNS interface name");
    }
    Ok(name.to_owned())
}

fn player_network(value: &str) -> Result<ipnet::IpNet, &'static str> {
    value
        .parse::<IpAddr>()
        .map(ipnet::IpNet::from)
        .or_else(|_| value.parse::<ipnet::IpNet>())
        .map_err(|_| "expected an IP address or CIDR network")
}

/// Normalize one trusted player origin for the CLI, mobile SDK and WAF.
/// Check the authority before URL normalization can discard a path or credentials.
pub fn parse_player_origin(rule: &str) -> Result<String, &'static str> {
    const INVALID: &str = "expected an HTTP(S) origin with no path, credentials or wildcard";
    let (_, authority) = rule.split_once("://").ok_or(INVALID)?;
    let authority = authority.strip_suffix('/').unwrap_or(authority);
    if authority.is_empty()
        || authority.ends_with(':')
        || authority.contains(['/', '\\', '@', '*', '%', '?', '#', ','])
        || rule.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(INVALID);
    }
    let url = url::Url::parse(rule).map_err(|_| INVALID)?;
    if !matches!(url.scheme(), "http" | "https") || !url.has_host() || url.port() == Some(0) {
        return Err(INVALID);
    }
    Ok(url.origin().ascii_serialization())
}

/// A UDP connect only selects a route. No datagram is sent.
pub(crate) fn lan_address() -> Option<IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    let local = socket.local_addr().ok()?.ip();
    matches!(local, IpAddr::V4(addr) if addr.is_private()).then_some(local)
}

// The default route can lead through a VPN, even while the TV is on Wi-Fi.
// Do not substitute another virtual interface when there is no physical LAN.
fn desktop_address() -> Option<IpAddr> {
    let interfaces = if_addrs::get_if_addrs().ok()?;
    let candidates = interfaces.iter().filter_map(|interface| {
        let if_addrs::IfAddr::V4(address) = &interface.addr else {
            return None;
        };
        if !interface.is_oper_up() || interface.is_p2p() || address.prefixlen > 30 {
            return None;
        }
        Some((interface.name.as_str(), address.ip))
    });
    choose_desktop_address(lan_address(), candidates)
}

fn choose_desktop_address<'a>(
    route: Option<IpAddr>,
    interfaces: impl Iterator<Item = (&'a str, std::net::Ipv4Addr)>,
) -> Option<IpAddr> {
    let mut fallback = None;
    for (name, address) in interfaces {
        if !address.is_private() {
            continue;
        }
        let name = name.to_ascii_lowercase();
        const VIRTUAL: &[&str] = &[
            "utun",
            "tun",
            "tap",
            "wg",
            "tailscale",
            "zerotier",
            "docker",
            "veth",
            "vbox",
            "vmnet",
            "virbr",
            "bridge",
            "br-",
            "awdl",
            "llw",
        ];
        if VIRTUAL.iter().any(|prefix| name.starts_with(prefix))
            || name.contains("vpn")
            || name.contains("wireguard")
            || name.contains("warp")
        {
            continue;
        }
        let ip = IpAddr::V4(address);
        if Some(ip) == route {
            return Some(ip);
        }
        if ["en", "eth", "wl", "wi-fi", "беспроводная сеть"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
        {
            fallback.get_or_insert(ip);
        }
    }
    fallback
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "PascalCase")]
pub struct Indexer {
    pub host: String,
    pub key: String,
    pub name: String,
    pub categories: String,
    pub cat_type: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "PascalCase")]
pub struct Settings {
    pub cache_size: u64,
    pub max_active_torrents: usize,
    pub reader_read_a_head: u32,
    pub preload_cache: u32,
    pub adaptive_preload: bool,
    pub smart_start: bool,
    pub use_disk: bool,
    pub torrents_save_path: PathBuf,
    pub remove_cache_on_drop: bool,
    pub retrackers_mode: u8,
    pub default_trackers: String,
    #[serde(rename = "TrackersListURL")]
    pub trackers_list_url: String,
    pub use_tracker_mirrors: bool,
    #[serde(rename = "EnableWebTorrent")]
    pub enable_webtorrent: bool,
    #[serde(rename = "WebTorrentSTUN")]
    pub webtorrent_stun: String,
    pub torrent_disconnect_timeout: u64,
    pub enable_debug: bool,
    #[serde(rename = "EnableDLNA")]
    pub enable_dlna: bool,
    pub enable_bonjour: bool,
    #[serde(rename = "MDNSHostname")]
    pub mdns_hostname: String,
    #[serde(rename = "MDNSInterfaces")]
    pub mdns_interfaces: Vec<String>,
    pub friendly_name: String,
    pub enable_rutor_search: bool,
    pub rutor_auto_update: bool,
    #[serde(rename = "RutorURL")]
    pub rutor_url: String,
    pub enable_torznab_search: bool,
    #[serde(deserialize_with = "nullable_indexers")]
    pub torznab_urls: Vec<Indexer>,
    #[serde(rename = "TMDBSettings")]
    pub tmdb_settings: Value,
    #[serde(rename = "EnableIPv6")]
    pub enable_ipv6: bool,
    #[serde(rename = "DisableTCP")]
    pub disable_tcp: bool,
    #[serde(rename = "DisableUTP")]
    pub disable_utp: bool,
    #[serde(rename = "DisableUPNP")]
    pub disable_upnp: bool,
    #[serde(rename = "DisableDHT")]
    pub disable_dht: bool,
    #[serde(rename = "DisablePEX")]
    pub disable_pex: bool,
    pub force_encrypt: bool,
    pub disable_upload: bool,
    pub download_rate_limit: u32,
    pub upload_rate_limit: u32,
    pub connections_limit: usize,
    pub peers_listen_port: u16,
    #[serde(rename = "EnableLPD")]
    pub enable_lpd: bool,
    #[serde(rename = "LPDIPv6")]
    pub lpd_ipv6: bool,
    pub responsive_mode: bool,
    pub track_timecode: bool,
    #[serde(rename = "MergeAllM3U")]
    pub merge_all_m3u: bool,
    #[serde(rename = "ShowFSActiveTorr")]
    pub show_fs_active_torr: bool,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

fn nullable_indexers<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<Indexer>, D::Error> {
    Ok(Option::<Vec<Indexer>>::deserialize(d)?.unwrap_or_default())
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            cache_size: 64 * MIB,
            max_active_torrents: 0,
            reader_read_a_head: 95,
            preload_cache: 50,
            adaptive_preload: cfg!(target_os = "android"),
            smart_start: false,
            use_disk: false,
            torrents_save_path: PathBuf::new(),
            remove_cache_on_drop: true,
            retrackers_mode: 1,
            default_trackers: DEFAULT_TRACKERS.join("\n"),
            trackers_list_url: String::new(),
            use_tracker_mirrors: true,
            enable_webtorrent: false,
            webtorrent_stun: "stun.cloudflare.com:3478".into(),
            torrent_disconnect_timeout: 30,
            enable_debug: false,
            enable_dlna: false,
            enable_bonjour: false,
            mdns_hostname: String::new(),
            mdns_interfaces: Vec::new(),
            friendly_name: "CrabServer".into(),
            enable_rutor_search: false,
            rutor_auto_update: false,
            rutor_url: "https://releases.yourok.ru/torr/rutor.ls".into(),
            enable_torznab_search: false,
            torznab_urls: vec![],
            tmdb_settings: serde_json::json!({
                "APIKey": "",
                "AutoSearch": false,
                "APIURL": "https://api.themoviedb.org",
                "ImageURL": "https://image.tmdb.org",
                "ImageURLRu": "https://imagetmdb.com"
            }),
            enable_ipv6: false,
            disable_tcp: false,
            disable_utp: false,
            disable_upnp: true,
            disable_dht: false,
            disable_pex: false,
            force_encrypt: false,
            disable_upload: false,
            download_rate_limit: 0,
            upload_rate_limit: 0,
            connections_limit: 25,
            peers_listen_port: 0,
            enable_lpd: false,
            lpd_ipv6: false,
            responsive_mode: false,
            track_timecode: false,
            merge_all_m3u: false,
            show_fs_active_torr: true,
            extra: Default::default(),
        }
    }
}

impl Settings {
    pub(crate) fn apply_host_limits(&mut self, args: &Args) {
        if crate::ROUTER_LITE {
            self.use_disk = false;
            self.cache_size = self.capacity(args);
            self.max_active_torrents = self.max_active_torrents.min(LITE_ACTIVE_TORRENTS);
            self.connections_limit = self.connections_limit.min(LITE_PEERS);
            self.disable_tcp = false;
            self.disable_utp = true;
            self.disable_upload = true;
            self.disable_upnp = true;
            self.enable_webtorrent = false;
            self.enable_lpd = false;
            self.enable_dlna = false;
            self.enable_bonjour = false;
            self.enable_rutor_search = false;
            self.rutor_auto_update = false;
            self.enable_torznab_search = false;
            self.use_tracker_mirrors = false;
            self.trackers_list_url.clear();
            // Avoid resolving the entire desktop fallback list on each magnet.
            let trackers = self.default_trackers.lines();
            self.default_trackers = trackers
                .clone()
                .filter(|url| url.starts_with("udp://"))
                .take(2)
                .chain(
                    trackers
                        .filter(|url| url.starts_with("http") && !url.contains(".local/"))
                        .take(2),
                )
                .collect::<Vec<_>>()
                .join("\n");
        }
        let Some(host) = args.embedded else {
            return;
        };
        self.enable_dlna = false;
        self.enable_bonjour = false;
        self.disable_upload |= host.no_upload;
        // The app container can move between launches. Never reuse a previous
        // installation's absolute path or a path supplied by a web catalogue.
        self.torrents_save_path.clone_from(&args.path);
        if self.use_disk
            && let Some(max) = host.max_disk_mib
        {
            self.cache_size = self.cache_size.min(u64::from(max) * MIB);
        }
    }

    pub fn update(&self, patch: Value) -> Result<Self> {
        let Value::Object(patch) = patch else {
            anyhow::bail!("sets must be an object");
        };
        let mut value = serde_json::to_value(self)?;
        if let Some(fields) = value.as_object_mut() {
            fields.extend(patch);
        }
        let mut next: Self = serde_json::from_value(value)?;
        next.validate()?;
        Ok(next)
    }

    pub fn validate(&mut self) -> Result<()> {
        if self.cache_size == 0 {
            self.cache_size = 64 * MIB;
        }
        if self.connections_limit == 0 {
            self.connections_limit = 25;
        }
        if self.torrent_disconnect_timeout == 0 {
            self.torrent_disconnect_timeout = 30;
        }
        self.reader_read_a_head = self.reader_read_a_head.clamp(5, 100);
        self.preload_cache = self.preload_cache.min(100);
        if self.friendly_name.trim().is_empty() {
            self.friendly_name = "CrabServer".into();
        }
        ensure!(
            self.friendly_name.len() <= 256 && !self.friendly_name.contains(char::is_control),
            "invalid FriendlyName"
        );
        if self.mdns_hostname.trim().is_empty() {
            self.mdns_hostname.clear();
        } else {
            self.mdns_hostname =
                parse_mdns_hostname(&self.mdns_hostname).map_err(anyhow::Error::msg)?;
        }
        ensure!(self.mdns_interfaces.len() <= 32, "too many mDNS interfaces");
        let mut interfaces = Vec::new();
        for value in &self.mdns_interfaces {
            let name = parse_mdns_interface(value).map_err(anyhow::Error::msg)?;
            if !interfaces.contains(&name) {
                interfaces.push(name);
            }
        }
        self.mdns_interfaces = interfaces;
        ensure!(
            (16 * 1024..=32768 * MIB).contains(&self.cache_size),
            "invalid CacheSize"
        );
        ensure!(
            self.max_active_torrents <= MAX_ACTIVE_TORRENTS,
            "MaxActiveTorrents must be between 0 and {MAX_ACTIVE_TORRENTS}"
        );
        ensure!(
            self.connections_limit <= 512,
            "ConnectionsLimit is too high"
        );
        ensure!(
            self.torrent_disconnect_timeout <= 86400,
            "timeout exceeds one day"
        );
        ensure!(self.retrackers_mode <= 3, "invalid RetrackersMode");
        ensure!(
            !(self.disable_tcp && self.disable_utp),
            "TCP and uTP cannot both be disabled"
        );
        ensure!(self.torznab_urls.len() <= 32, "too many indexers");
        ensure!(
            self.default_trackers.len() <= 64 * 1024,
            "tracker list is too long"
        );
        self.webtorrent_stun = self.webtorrent_stun.trim().to_owned();
        if !self.webtorrent_stun.is_empty() {
            ensure!(
                self.webtorrent_stun.len() <= 255
                    && self
                        .webtorrent_stun
                        .parse::<axum::http::uri::Authority>()
                        .is_ok_and(|addr| {
                            addr.port_u16().is_some_and(|port| port > 0)
                                && !addr.host().is_empty()
                                && !addr.as_str().contains(['@', '%'])
                        }),
                "WebTorrentSTUN must be a host:port pair"
            );
        }
        self.rutor_url = self.rutor_url.trim().to_owned();
        ensure!(
            self.rutor_url.len() <= 4096
                && url::Url::parse(&self.rutor_url).is_ok_and(|url| {
                    matches!(url.scheme(), "http" | "https")
                        && url.has_host()
                        && url.username().is_empty()
                        && url.password().is_none()
                        && url.fragment().is_none()
                }),
            "RutorURL must be an HTTP(S) URL without credentials"
        );
        self.trackers_list_url = self.trackers_list_url.trim().to_owned();
        if !self.trackers_list_url.is_empty() {
            ensure!(
                self.trackers_list_url.len() <= 4096
                    && url::Url::parse(&self.trackers_list_url).is_ok_and(|url| {
                        matches!(url.scheme(), "http" | "https")
                            && url.has_host()
                            && url.username().is_empty()
                            && url.password().is_none()
                    }),
                "TrackersListURL must be an HTTP(S) URL without credentials"
            );
        }
        ensure!(
            self.download_rate_limit <= u32::MAX / 1024,
            "invalid DownloadRateLimit"
        );
        ensure!(
            self.upload_rate_limit <= u32::MAX / 1024,
            "invalid UploadRateLimit"
        );
        ensure!(
            self.peers_listen_port == 0 || self.peers_listen_port >= 1024,
            "PeersListenPort must be 0 or 1024..65535"
        );
        ensure!(
            serde_json::to_vec(self)?.len() <= 256 * 1024,
            "settings exceed 256 KiB"
        );
        Ok(())
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.torrent_disconnect_timeout)
    }

    pub(crate) fn active_torrent_limit(&self) -> usize {
        match self.max_active_torrents {
            0 if crate::ROUTER_LITE => LITE_ACTIVE_TORRENTS,
            0 => MAX_ACTIVE_TORRENTS,
            limit => limit,
        }
    }

    /// A magnet can need an additional round of peer discovery before playback.
    pub(crate) fn metadata_timeout(&self) -> Duration {
        self.timeout()
            .saturating_add(Duration::from_secs(60))
            .min(Duration::from_secs(120))
    }

    pub fn capacity(&self, args: &Args) -> u64 {
        if self.use_disk {
            self.cache_size
        } else {
            self.cache_size.min(u64::from(args.memory_mib) * MIB)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "router-lite")]
    #[test]
    fn lite_limits_override_larger_saved_and_launch_values() -> Result<()> {
        let mut args = Args::local(0, "data")?;
        assert_eq!((args.memory_mib, args.max_readers), (8, 2));
        args.memory_mib = 128;
        args.max_readers = 32;
        args.apply_router_limits();
        assert!(args.httpauth);
        assert_eq!((args.memory_mib, args.max_readers), (8, 2));
        let mut settings = Settings {
            use_disk: true,
            max_active_torrents: 64,
            enable_webtorrent: true,
            enable_bonjour: true,
            enable_dlna: true,
            enable_lpd: true,
            ..Default::default()
        };
        settings.apply_host_limits(&args);
        assert_eq!(settings.cache_size, 8 * MIB);
        assert_eq!(settings.active_torrent_limit(), 2);
        assert_eq!(settings.connections_limit, 6);
        assert_eq!(settings.default_trackers.lines().count(), 4);
        assert!(settings.disable_utp && settings.disable_upload && settings.disable_upnp);
        assert!(!settings.disable_tcp && !settings.use_disk && !settings.enable_webtorrent);
        assert!(!settings.enable_lpd && !settings.enable_dlna && !settings.enable_bonjour);
        args.memory_mib = 4;
        args.max_readers = 1;
        args.apply_router_limits();
        settings.apply_host_limits(&args);
        assert_eq!(settings.capacity(&args), 4 * MIB);
        assert_eq!(args.max_readers, 1);
        Ok(())
    }

    #[test]
    fn playback_reader_limit_is_bounded() {
        for invalid in ["0", "129", "-1"] {
            assert!(Args::try_parse_from(["test", "--max-readers", invalid]).is_err());
        }
        for valid in [1, 16, 48, 128] {
            let args = Args::parse_from(["test", "--max-readers", &valid.to_string()]);
            assert_eq!(args.max_readers, valid);
        }
    }

    #[test]
    fn bonjour_settings_accept_one_local_label_and_distinct_interfaces() {
        let settings = Settings::default()
            .update(serde_json::json!({
                "MDNSHostname": " Home-TV.LOCAL. ",
                "MDNSInterfaces": [" en0 ", "Ethernet 2", "en0"]
            }))
            .unwrap();
        assert_eq!(settings.mdns_hostname, "home-tv");
        assert_eq!(settings.mdns_interfaces, ["en0", "Ethernet 2"]);
        let reset = settings
            .update(serde_json::json!({
                "MDNSHostname": " ", "MDNSInterfaces": []
            }))
            .unwrap();
        assert!(reset.mdns_hostname.is_empty());
        assert!(reset.mdns_interfaces.is_empty());
        assert!(parse_mdns_hostname(&"a".repeat(63)).is_ok());
        for invalid in [
            "a.b",
            ".local",
            "tv.",
            "tv_name",
            "-tv",
            "tv-",
            "t v",
            &"a".repeat(64),
        ] {
            assert!(Args::try_parse_from(["test", "--mdns-hostname", invalid]).is_err());
            assert!(
                settings
                    .update(serde_json::json!({"MDNSHostname": invalid}))
                    .is_err()
            );
        }
        for invalid in [vec![" "], vec!["en0,en1"], vec!["a\nb"], vec!["en0"; 33]] {
            assert!(
                settings
                    .update(serde_json::json!({"MDNSInterfaces": invalid}))
                    .is_err()
            );
        }
    }

    #[test]
    fn desktop_prefers_the_routed_lan_and_ignores_tunnels() {
        let wifi = std::net::Ipv4Addr::new(192, 168, 2, 195);
        let wired = std::net::Ipv4Addr::new(172, 16, 0, 4);
        let vpn = std::net::Ipv4Addr::new(10, 8, 0, 2);
        let interfaces = [("utun4", vpn), ("en1", wifi), ("eth0", wired)];
        let choose = |route| choose_desktop_address(route, interfaces.into_iter());
        assert_eq!(choose(Some(wired.into())), Some(wired.into()));
        assert_eq!(choose(Some(vpn.into())), Some(wifi.into()));
        assert_eq!(choose(None), Some(wifi.into()));
        let excluded = [
            ("docker0", wired),
            ("WireGuard", vpn),
            ("en0", std::net::Ipv4Addr::new(192, 0, 2, 1)),
        ];
        assert_eq!(
            choose_desktop_address(Some(vpn.into()), excluded.into_iter()),
            None
        );
    }

    #[test]
    fn only_one_hls_engine_can_be_enabled() {
        let mut args = Args::parse_from(["crabserver", "--gst"]);
        assert!(args.validate_media().is_ok());
        args.hls = true;
        assert!(args.validate_media().is_err());
        args.gst = false;
        assert!(args.validate_media().is_ok());
        args.gst_worker = Some("crabserver-gst".into());
        assert!(args.validate_media().is_err());
    }

    #[test]
    fn metadata_gets_an_extra_minute_without_extending_idle_or_stream_timeouts() {
        let mut settings = Settings::default();
        assert_eq!(settings.timeout(), Duration::from_secs(30));
        assert_eq!(settings.metadata_timeout(), Duration::from_secs(90));
        settings.torrent_disconnect_timeout = 5;
        assert_eq!(settings.metadata_timeout(), Duration::from_secs(65));
        settings.torrent_disconnect_timeout = 86400;
        assert_eq!(settings.metadata_timeout(), Duration::from_secs(120));
    }

    #[test]
    fn wire_names_and_partial_updates() {
        let value = serde_json::to_value(Settings::default()).unwrap();
        assert_eq!(value["ReaderReadAHead"], 95);
        assert_eq!(value["CacheSize"], 64 * MIB);
        assert_eq!(value["MaxActiveTorrents"], 0);
        assert_eq!(value["DisableDHT"], false);
        assert_eq!(value["DisableUpload"], false);
        assert_eq!(value["UseTrackerMirrors"], true);
        let settings = Settings::default()
            .update(serde_json::json!({
                "TrackTimecode": true,
                "PreloadCache": 120,
                "TorznabUrls": null
            }))
            .unwrap();
        assert_eq!(settings.preload_cache, 100);
        assert!(settings.track_timecode);
        assert_eq!(settings.connections_limit, 25);
        assert!(
            settings
                .update(serde_json::json!({"CacheSize": -1}))
                .is_err()
        );
    }
}
