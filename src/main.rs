use anyhow::Result;
use clap::{ArgMatches, CommandFactory, FromArgMatches, parser::ValueSource};
use crabserver::{CrabServer, config::Args, store::Store};
use tracing::warn;
use tracing_subscriber::{EnvFilter, prelude::*, reload};

fn log_filter(debug: bool) -> EnvFilter {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn,crabserver=info".into());
    if debug {
        filter
            .add_directive("crabserver=debug".parse().unwrap())
            .add_directive("librqbit=debug".parse().unwrap())
    } else {
        filter
    }
}

enum Exit {
    Done,
    #[cfg(feature = "desktop-updates")]
    Restart(crabserver::http::updates::Prepared),
}

fn main() -> Result<()> {
    // Avoid competing for the same cores on small servers. Keep the existing
    // ceiling on larger hosts and the multi-thread runtime for blocking I/O.
    let workers = if crabserver::ROUTER_LITE {
        1
    } else {
        std::thread::available_parallelism().map_or(2, |n| n.get().min(4))
    };
    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    runtime.worker_threads(workers).enable_all();
    if crabserver::ROUTER_LITE {
        // DNS lookups can outlive a closed torrent. Limit their thread pool
        // while leaving room for the engine's six blocking I/O operations.
        runtime.max_blocking_threads(10);
        runtime.thread_keep_alive(std::time::Duration::from_secs(3));
    }
    let exit = runtime.build()?.block_on(run())?;
    match exit {
        Exit::Done => Ok(()),
        #[cfg(feature = "desktop-updates")]
        Exit::Restart(prepared) => prepared.restart(),
    }
}

fn desktop_session() -> bool {
    let present = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    if present("SSH_CONNECTION") || present("SSH_CLIENT") || present("SSH_TTY") {
        return false;
    }
    if cfg!(windows) {
        return std::env::var("SESSIONNAME").is_ok_and(|name| name.eq_ignore_ascii_case("Console"));
    }
    cfg!(target_os = "macos")
        || present("DISPLAY")
        || present("WAYLAND_DISPLAY")
        || matches!(
            std::env::var("XDG_SESSION_TYPE").as_deref(),
            Ok("wayland" | "x11")
        )
}

fn startup_args(matches: &ArgMatches, desktop: bool) -> clap::error::Result<Args> {
    let mut args = Args::from_arg_matches(matches)?;
    args.standalone = Some(desktop && std::env::var_os("INVOCATION_ID").is_none());
    // Only the standalone desktop launcher gets this default. An explicit
    // network profile (including CRAB_LAN=false) always takes precedence.
    if desktop
        && matches.value_source("lan") == Some(ValueSource::DefaultValue)
        && matches.value_source("prisma") == Some(ValueSource::DefaultValue)
        && args.ip.is_empty()
        && args.origin.is_empty()
        && args.player_origins.is_empty()
        && args.trusted_proxy.is_none()
        && args.public_url.is_none()
        && !args.offline
        && !args.ssl
    {
        args.automatic_lan = true;
        args.lan = true;
    }
    Ok(args)
}

async fn run() -> Result<Exit> {
    let matches = Args::command().get_matches();
    let args = startup_args(&matches, desktop_session()).unwrap_or_else(|error| error.exit());
    #[cfg(feature = "router-lite")]
    if let Some(path) = &args.init_lite {
        crabserver::http::init_lite(path)?;
        return Ok(Exit::Done);
    }
    if args.hash_password {
        anyhow::ensure!(!crabserver::ROUTER_LITE, "use --init-lite DIRECTORY");
        use std::io::Read;
        let mut password = zeroize::Zeroizing::new(Vec::new());
        std::io::stdin().take(4097).read_to_end(&mut password)?;
        println!("{}", crabserver::http::hash_password(&password)?);
        return Ok(Exit::Done);
    }
    let (filter, logging) = reload::Layer::new(log_filter(false));
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_target(false))
        .init();
    if let Some(source) = args.import_torrserver.as_ref() {
        let store = Store::open(&args.path, false)?;
        let result = store.import_torrserver(source)?;
        println!(
            "Imported {} torrents, {} viewing positions, settings imported = {}",
            result.torrents, result.viewed, result.settings
        );
        if result.filters {
            println!(
                "Imported access filters. If locked out, stop the server and run --reset-waf with the same --path."
            );
        }
        return Ok(Exit::Done);
    }
    if args.reset_waf {
        anyhow::ensure!(
            args.path.join("crabserver.redb").is_file(),
            "no CrabServer database in {}",
            args.path.display()
        );
        let store = Store::open(&args.path, false)?;
        crabserver::http::reset_waf(&store).await?;
        println!("Custom access filters reset. The server has not been started.");
        return Ok(Exit::Done);
    }

    let ui = args.ui;
    let mut server = CrabServer::start(args).await?;
    #[cfg(feature = "desktop-updates")]
    let ui = !crabserver::http::updates::confirm_restart()? && ui;
    let mut settings = server.subscribe_settings();
    tokio::spawn(async move {
        let mut debug = false;
        loop {
            let enabled = settings.borrow_and_update().enable_debug;
            if enabled != debug {
                if let Err(error) = logging.reload(log_filter(enabled)) {
                    warn!(%error, "cannot change logging level");
                    return;
                }
                debug = enabled;
                tracing::debug!("verbose logging enabled");
            }
            if settings.changed().await.is_err() {
                return;
            }
        }
    });
    if ui {
        open_browser(server.url());
    }

    tokio::select! {
        signal = wait_for_shutdown() => {
            server.stop().await?;
            signal?;
            Ok(Exit::Done)
        }
        result = server.wait() => {
            result?;
            #[cfg(feature = "desktop-updates")]
            if let Some(prepared) = server.take_update() {
                return Ok(Exit::Restart(prepared));
            }
            Ok(Exit::Done)
        }
    }
}

async fn wait_for_shutdown() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result?,
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}

fn open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let command = "open";
    #[cfg(windows)]
    let command = "explorer.exe";
    #[cfg(not(any(windows, target_os = "macos")))]
    let command = "xdg-open";
    if let Err(error) = std::process::Command::new(command).arg(url).spawn() {
        warn!(%error, "could not open web browser");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(options: &[&str], desktop: bool) -> Args {
        let matches = Args::command()
            .mut_args(|arg| arg.env(None))
            .no_binary_name(true)
            .try_get_matches_from(options)
            .unwrap();
        startup_args(&matches, desktop).unwrap()
    }

    #[test]
    fn only_direct_desktop_launches_default_to_lan() {
        assert!(parse(&[], true).lan);
        assert!(parse(&[], true).automatic_lan);
        assert!(!parse(&["--lan"], true).automatic_lan);
        assert!(parse(&["--port", "8091", "--ui", "--gst"], true).lan);
        assert!(!parse(&[], false).lan);
        assert!(parse(&["--lan"], false).lan);
        for options in [
            &["--ip", "127.0.0.1"][..],
            &["--ip", "0.0.0.0"],
            &["--prisma"],
            &["--player-origin", "https://player.example"],
            &["--origin", "*"],
            &["--public-url", "https://server.example"],
            &["--httpauth", "--trusted-proxy", "127.0.0.1"],
            &["--offline"],
            &["--ssl"],
        ] {
            assert!(!parse(options, true).lan, "{options:?}");
        }
    }
}
