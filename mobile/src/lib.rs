//! Process-wide server for applications without a Tokio runtime of their own.
//! The host owns the data directory. No CLI, signal handlers, shell or global
//! logging configuration are involved in this API.

use std::{
    path::Path,
    sync::{Mutex, MutexGuard},
    time::Duration,
};

use crabserver::{
    CrabServer,
    config::{Args, Embedded, parse_player_origin},
};
use tokio::runtime::{Builder, Runtime};

#[cfg(feature = "android")]
mod android;
#[cfg(not(target_os = "android"))]
mod apple;

const INVALID_ARGUMENTS: i32 = -1;
const ALREADY_STARTED: i32 = -2;
const START_FAILED: i32 = -3;
const STOP_FAILED: i32 = -4;
const INTERNAL_ERROR: i32 = -5;

enum Client<'a> {
    Native,
    #[cfg(feature = "android")]
    Configured {
        webdav: bool,
        prisma: bool,
        user: &'a str,
        password: &'a str,
        ffprobe: &'a str,
    },
    Web(&'a str),
    #[cfg(not(target_os = "android"))]
    TsBridge,
}

struct Instance {
    server: CrabServer,
    runtime: Runtime,
    port: u16,
    #[cfg(not(target_os = "android"))]
    bridge: Option<apple::Clients>,
}

static INSTANCE: Mutex<Option<Instance>> = Mutex::new(None);

impl Instance {
    fn launch(port: u16, dir: &Path, host: Embedded, client: Client<'_>) -> Result<Self, i32> {
        if !dir.is_absolute() {
            return Err(INVALID_ARGUMENTS);
        }
        let mut args = Args::local(port, dir).map_err(|_| INVALID_ARGUMENTS)?;
        args.memory_mib = 64;
        args.embedded = Some(host);
        match client {
            Client::Native => {}
            #[cfg(feature = "android")]
            Client::Configured {
                webdav,
                prisma,
                user,
                password,
                ffprobe,
            } => {
                args.webdav = webdav;
                // Args::local pins the listener to 127.0.0.1 even with player access.
                args.prisma = prisma;
                if !user.is_empty() || !password.is_empty() {
                    args.set_embedded_account(user, password)
                        .map_err(|_| INVALID_ARGUMENTS)?;
                }
                if !ffprobe.is_empty() {
                    let path = Path::new(ffprobe);
                    if !path.is_absolute() || !path.is_file() {
                        return Err(INVALID_ARGUMENTS);
                    }
                    args.ffprobe_path = Some(path.to_owned());
                }
            }
            Client::Web(origin) => {
                let origin = parse_player_origin(origin).map_err(|_| INVALID_ARGUMENTS)?;
                args.player_origins.push(origin);
            }
            #[cfg(not(target_os = "android"))]
            Client::TsBridge => args.prisma = true,
        }

        let runtime = Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("crabserver-kit")
            .enable_all()
            .build()
            .map_err(|_| START_FAILED)?;
        let server = runtime
            .block_on(CrabServer::start(args))
            .map_err(|_| START_FAILED)?;
        let port = server
            .url()
            .trim_end_matches('/')
            .rsplit_once(':')
            .and_then(|(_, value)| value.parse::<u16>().ok())
            .ok_or(START_FAILED)?;
        Ok(Self {
            server,
            runtime,
            port,
            #[cfg(not(target_os = "android"))]
            bridge: None,
        })
    }

    fn stop(self) -> Result<(), i32> {
        let result = self.runtime.block_on(self.server.stop());
        self.runtime.shutdown_timeout(Duration::from_secs(1));
        result.map_err(|_| STOP_FAILED)
    }
}

fn acquire() -> Result<MutexGuard<'static, Option<Instance>>, i32> {
    let mut slot = INSTANCE.lock().map_err(|_| INTERNAL_ERROR)?;
    // The local panel can request HTTP shutdown independently of the host.
    if slot
        .as_ref()
        .is_some_and(|instance| !instance.server.is_running())
        && let Some(previous) = slot.take()
    {
        previous.stop()?;
    }
    Ok(slot)
}

fn start(port: i32, directory: &str, origin: Option<&str>) -> Result<i32, i32> {
    start_client(port, directory, origin.map_or(Client::Native, Client::Web))
}

fn start_client(port: i32, directory: &str, client: Client<'_>) -> Result<i32, i32> {
    let port = u16::try_from(port).map_err(|_| INVALID_ARGUMENTS)?;
    if directory.contains('\0') {
        return Err(INVALID_ARGUMENTS);
    }
    let mut slot = acquire()?;
    if slot.is_some() {
        return Err(ALREADY_STARTED);
    }
    let instance = Instance::launch(port, Path::new(directory), Embedded::default(), client)?;
    let port = instance.port;
    *slot = Some(instance);
    Ok(i32::from(port))
}

fn stop() -> Result<i32, i32> {
    let mut slot = INSTANCE.lock().map_err(|_| INTERNAL_ERROR)?;
    if let Some(instance) = slot.take() {
        instance.stop()?;
    }
    Ok(0)
}

fn current_port() -> Result<i32, i32> {
    let slot = INSTANCE.lock().map_err(|_| INTERNAL_ERROR)?;
    let port = slot
        .as_ref()
        .filter(|instance| instance.server.is_running())
        .map_or(0, |instance| i32::from(instance.port));
    Ok(port)
}

fn guarded(f: impl FnOnce() -> Result<i32, i32> + std::panic::UnwindSafe) -> i32 {
    match std::panic::catch_unwind(f) {
        Ok(Ok(value)) | Ok(Err(value)) => value,
        Err(_) => INTERNAL_ERROR,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::TcpStream,
    };

    use super::*;

    fn http(port: i32, route: &str, origin: &str, status: u16) -> String {
        request(port, route, origin, "", status)
    }

    fn request(port: i32, route: &str, origin: &str, auth: &str, status: u16) -> String {
        let origin = if origin.is_empty() {
            String::new()
        } else {
            format!("Origin: {origin}\r\n")
        };
        let method = if route == "dav/" { "PROPFIND" } else { "GET" };
        send(port, method, route, &format!("{origin}{auth}"), "", status)
    }

    fn send(
        port: i32,
        method: &str,
        route: &str,
        headers: &str,
        data: &str,
        status: u16,
    ) -> String {
        let mut client = TcpStream::connect(("127.0.0.1", port as u16)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write!(
            client,
            "{method} /{route} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{data}",
            data.len()
        )
        .unwrap();
        let mut body = String::new();
        client.read_to_string(&mut body).unwrap();
        assert!(body.starts_with(&format!("HTTP/1.1 {status} ")), "{body}");
        body
    }

    #[test]
    fn embedded_lifecycle_binds_loopback_and_reopens_the_same_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        assert_eq!(start(65536, path, None), Err(INVALID_ARGUMENTS));
        assert_eq!(start(0, "", None), Err(INVALID_ARGUMENTS));
        for origin in [
            "",
            "*",
            "null",
            "https://player.test/page",
            "http://user@host",
        ] {
            assert_eq!(start(0, path, Some(origin)), Err(INVALID_ARGUMENTS));
        }
        let port = start(0, path, None).unwrap();
        assert!(port > 0);
        assert_eq!(current_port(), Ok(port));
        assert_eq!(start(0, path, None), Err(ALREADY_STARTED));
        assert!(http(port, "echo", "", 200).ends_with(crabserver::VERSION));
        assert!(http(port, "version", "", 200).contains(r#""addresses":["127.0.0.1"]"#));
        let player = "https://lampa.mx";
        http(port, "echo", player, 403);
        assert_eq!(stop(), Ok(0));
        assert_eq!(stop(), Ok(0));
        assert_eq!(current_port(), Ok(0));
        assert_eq!(start(port, path, Some("https://LAMPA.mx:443/")), Ok(port));
        assert!(http(port, "echo", player, 200).ends_with(crabserver::VERSION));
        assert!(http(port, "version", player, 200).contains(r#""admin":false"#));
        http(port, "waf", player, 403);
        http(port, "echo", "http://lampa.mx", 403);
        http(port, "echo", "https://prisma.ws", 403);
        assert_eq!(stop(), Ok(0));
        assert_eq!(start(port, path, Some("https://web.vokino.pro")), Ok(port));
        let reply = http(port, "echo", "https://web.vokino.pro", 200);
        assert!(reply.ends_with(&format!("1.2 {}", crabserver::VERSION)));
        http(port, "echo", player, 403);
        assert_eq!(stop(), Ok(0));
        assert_eq!(start(port, path, None), Ok(port));
        http(port, "echo", "https://web.vokino.pro", 403);
        assert_eq!(stop(), Ok(0));
        #[cfg(feature = "android")]
        {
            let client = Client::Configured {
                webdav: true,
                prisma: false,
                user: "viewer",
                password: "secret",
                ffprobe: "",
            };
            assert_eq!(start_client(port, path, client), Ok(port));
            http(port, "echo", "http://prisma.ws", 403);
            http(port, "dav/", "", 401);
            http(port, "version", "", 401);
            let auth = "Authorization: Basic dmlld2VyOnNlY3JldA==\r\n";
            let version = request(port, "version", "", auth, 200);
            assert!(version.contains(r#""webdav":true"#));
            request(port, "dav/", "", auth, 207);
            assert!(!dir.path().join("accs.db").exists());
            assert_eq!(stop(), Ok(0));

            let client = Client::Configured {
                webdav: true,
                prisma: true,
                user: "viewer",
                password: "secret",
                ffprobe: "",
            };
            assert_eq!(start_client(port, path, client), Ok(port));
            for origin in [
                "http://prisma.ws",
                "https://prisma.kim",
                "https://other.example",
            ] {
                http(port, "version", origin, 401);
                let version = request(port, "version", origin, auth, 200);
                assert!(version.contains(r#""addresses":["127.0.0.1"]"#));
                assert!(version.contains(r#""admin":false"#));
                assert!(version.contains(&format!("access-control-allow-origin: {origin}")));
                let headers = format!("Origin: {origin}\r\nSec-Fetch-Site: cross-site\r\n");
                let options = format!("{headers}Access-Control-Request-Method: POST\r\n");
                let preflight = send(port, "OPTIONS", "torrents", &options, "", 204);
                assert!(preflight.contains("access-control-allow-private-network: true"));
                let form =
                    format!("{headers}{auth}Content-Type: application/x-www-form-urlencoded\r\n");
                let settings = send(port, "POST", "settings", &form, r#"{"action":"get"}"#, 200);
                assert!(settings.contains(r#""CacheSize":"#));
                send(port, "POST", "torrents", &form, r#"{"action":"list"}"#, 200);
                request(port, "waf", origin, auth, 403);
                request(port, "dav/", origin, auth, 403);
            }
            http(port, "echo", "https://mirror.lampa.click", 403);
            http(port, "echo", "https://mirror.torrstream.online", 200);
            http(port, "echo", "https://lampa.mx", 200);
            assert_eq!(stop(), Ok(0));
        }
    }
}
