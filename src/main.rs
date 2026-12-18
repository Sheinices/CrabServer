use anyhow::Result;
use clap::Parser;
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

fn main() -> Result<()> {
    // Avoid competing for the same cores on small servers. Keep the existing
    // ceiling on larger hosts and the multi-thread runtime for blocking I/O.
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get().min(4));
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> Result<()> {
    let args = Args::parse();
    if args.hash_password {
        use std::io::Read;
        let mut password = zeroize::Zeroizing::new(Vec::new());
        std::io::stdin().take(4097).read_to_end(&mut password)?;
        println!("{}", crabserver::http::hash_password(&password)?);
        return Ok(());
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
        return Ok(());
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
        return Ok(());
    }

    let ui = args.ui;
    let mut server = CrabServer::start(args).await?;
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
            signal
        }
        result = server.wait() => result,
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
