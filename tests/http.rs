mod common;

use std::{sync::Arc, time::Duration};

use anyhow::Result;
use axum::{Extension, extract::ConnectInfo};
use clap::Parser;
use common::{Seeder, data};
use crabserver::{
    VERSION,
    config::{Args, MIB},
    http::App,
    library::Library,
};
use reqwest::{
    Client, Response, StatusCode, header,
    multipart::{Form, Part},
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, task::JoinHandle};

struct Server {
    app: App,
    base: String,
    client: Client,
    task: JoinHandle<std::io::Result<()>>,
}

impl Server {
    async fn start(dir: &std::path::Path, args: &[&str]) -> Result<Self> {
        let config = Args::parse_from(
            ["crabserver", "--offline", "--path", dir.to_str().unwrap()]
                .into_iter()
                .chain(args.iter().copied()),
        );
        let library = Library::open(config)?;
        let app = App::new(library)?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let router = app
            .router()
            .into_make_service_with_connect_info::<std::net::SocketAddr>();
        let stop = app.shutdown.clone();
        let task = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(stop.cancelled_owned())
                .await
        });
        let client = Client::builder()
            .timeout(Duration::from_secs(12))
            .no_proxy()
            .build()?;
        Ok(Self {
            app,
            base,
            client,
            task,
        })
    }

    async fn stop(self) -> Result<()> {
        drop(self.client);
        self.app.shutdown.cancel();
        self.task.await??;
        let library = self.app.library.clone();
        drop(self.app);
        library.shutdown().await;
        // Axum signals completion before its connection task drops the router.
        // Retain the last reference here so closing redb is synchronous with
        // this method, even when the next test step reopens the same path.
        tokio::time::timeout(Duration::from_secs(3), async {
            while Arc::strong_count(&library) > 1 {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        Ok(())
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    async fn post(&self, path: &str, body: Value) -> Result<Response> {
        Ok(self
            .client
            .post(self.url(path))
            .body(body.to_string())
            .send()
            .await?)
    }

    async fn query(&self, path: &str, body: Value) -> Result<Value> {
        Ok(self
            .post(path, body)
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    async fn upload(&self, bytes: bytes::Bytes) -> Result<Value> {
        let form = Form::new()
            .part(
                "file",
                Part::bytes(bytes.to_vec()).file_name("test.torrent"),
            )
            .text("title", "Тест №1")
            .text("save", "true");
        Ok(self
            .client
            .post(self.url("/torrent/upload"))
            .multipart(form)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }
}

// Simulate a remote peer only inside the test router. Production never
// accepts a client address from X-Forwarded-For or any other HTTP header.
async fn peer(
    server: &Server,
    router: axum::Router,
    addr: &str,
) -> Result<(String, JoinHandle<()>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let ip: std::net::SocketAddr = addr.parse()?;
    let router = router.layer(Extension(ConnectInfo(ip)));
    let stop = server.app.shutdown.clone();
    let task = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(stop.cancelled_owned())
            .await
            .unwrap();
    });
    Ok((base, task))
}

#[path = "http/access.rs"]
mod access;
#[path = "http/catalog.rs"]
mod catalog;
#[path = "http/dlna.rs"]
mod dlna;
#[cfg(feature = "external-media")]
#[path = "http/hls.rs"]
mod hls;
#[path = "http/library.rs"]
mod library;
#[path = "http/mcp.rs"]
mod mcp;
#[path = "http/msx.rs"]
mod msx;
#[path = "http/openapi.rs"]
mod openapi;
#[path = "http/playback.rs"]
mod playback;
#[path = "http/players.rs"]
mod players;
#[path = "http/preload.rs"]
mod preload;
#[path = "http/security.rs"]
mod security;
#[path = "http/storage.rs"]
mod storage;
#[path = "http/tls.rs"]
mod tls;

#[path = "http/waf.rs"]
mod waf;
#[path = "http/web.rs"]
mod web;
