//! A mobile host can change Wi-Fi without restarting the local player, torrent
//! engine or database. Only one private IPv4 listener can be active at a time.

use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::atomic::Ordering,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum_server::Handle;
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

use super::App;

pub(crate) struct Network(mpsc::Sender<Change>);

struct Change {
    address: Option<Ipv4Addr>,
    reply: oneshot::Sender<Result<()>>,
}

impl Network {
    pub fn start(app: &App) -> Option<(Self, JoinHandle<()>)> {
        let args = &app.library.args;
        if args.embedded.is_none() || args.ssl || args.ip != [Ipv4Addr::LOCALHOST] {
            return None;
        }
        let (sender, receiver) = mpsc::channel(1);
        Some((Self(sender), tokio::spawn(run(app.clone(), receiver))))
    }

    pub async fn set_address(&self, address: Option<Ipv4Addr>) -> Result<()> {
        let (reply, result) = oneshot::channel();
        self.0
            .send(Change { address, reply })
            .await
            .map_err(|_| anyhow::anyhow!("server stopped"))?;
        result.await.context("server stopped")?
    }
}

struct Listener {
    handle: Handle<SocketAddr>,
    task: JoinHandle<std::io::Result<()>>,
}

impl Listener {
    async fn bind(app: &App, address: Ipv4Addr) -> Result<Self> {
        ensure!(address.is_private(), "expected a private IPv4 address");
        let tcp = TcpListener::bind((address, app.http_port())).await?;
        let handle = Handle::new();
        let service = app
            .router()
            .into_make_service_with_connect_info::<SocketAddr>();
        let server = axum_server::from_tcp(tcp.into_std()?)?
            .handle(handle.clone())
            .first_request_timeout(Duration::from_secs(12));
        let task = tokio::spawn(server.serve(service));
        app.mobile_address
            .store(address.to_bits(), Ordering::Release);
        Ok(Self { handle, task })
    }

    async fn close(self, app: &App) {
        self.handle.shutdown();
        let _ = self.task.await;
        app.mobile_address.store(0, Ordering::Release);
    }
}

async fn run(app: App, mut changes: mpsc::Receiver<Change>) {
    let mut listener: Option<Listener> = None;
    loop {
        let stopped = async {
            match listener.as_mut() {
                Some(active) => (&mut active.task).await,
                None => std::future::pending().await,
            }
        };
        let change = tokio::select! {
            _ = app.shutdown.cancelled() => break,
            Some(change) = changes.recv() => change,
            result = stopped => {
                tracing::warn!(?result, "mobile listener stopped");
                app.mobile_address.store(0, Ordering::Release);
                listener = None;
                continue;
            }
        };
        if change.address == app.mobile_address() {
            let _ = change.reply.send(Ok(()));
            continue;
        }
        // Retire the previous interface even when the new one cannot bind.
        if let Some(previous) = listener.take() {
            previous.close(&app).await;
        }
        let result = match change.address {
            Some(ip) => Listener::bind(&app, ip)
                .await
                .map(|bound| listener = Some(bound)),
            None => Ok(()),
        };
        let _ = change.reply.send(result);
    }
    if let Some(previous) = listener {
        previous.close(&app).await;
    }
}
