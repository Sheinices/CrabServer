use std::{io::Write, path::Path, sync::Arc, time::Duration};

use anyhow::Result;
use axum::{Router, routing::get};
use crabserver::{CrabServer, config::Args, store::Store};
use flate2::{Compression, write::DeflateEncoder};
use reqwest::{Client, Url};
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    sync::Notify,
    time::{sleep, timeout},
};
use tokio_util::task::AbortOnDropHandle;

fn snapshot(data: &[u8]) -> Vec<u8> {
    let mut compressed = DeflateEncoder::new(Vec::new(), Compression::fast());
    compressed.write_all(data).unwrap();
    compressed.finish().unwrap()
}

async fn wait_for_index(client: &Client, url: &Url, failed: bool) -> Result<Value> {
    timeout(Duration::from_secs(5), async {
        loop {
            let version: Value = client
                .get(url.join("version")?)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            let state = &version["rutor_index"];
            if state["busy"] == false
                && state["failed"] == failed
                && (failed || state["records"] == 2)
            {
                return Ok(state.clone());
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await?
}

fn has_temporary_file(path: &Path) -> bool {
    path.read_dir().unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".rutor-")
    })
}

#[tokio::test]
async fn only_complete_current_snapshots_replace_the_searchable_catalog() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rutor.ls");
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let source = format!("http://{}", listener.local_addr()?);
    let valid = snapshot(br#"[{"Name":"First","Year":2026},{"Name":"Second"}]"#);
    let bytes = valid.clone();
    let mut truncated = valid.clone();
    truncated.pop();
    let pending = Arc::new(Notify::new());
    let signal = pending.clone();
    let routes = Router::new()
        .route("/ok", get(move || async move { bytes }))
        .route("/broken", get(move || async move { truncated }))
        .route(
            "/slow",
            get(move || async move {
                signal.notify_one();
                sleep(Duration::from_secs(10)).await;
                snapshot(br#"[{"Name":"Stale"}]"#)
            }),
        );
    let _source =
        AbortOnDropHandle::new(tokio::spawn(
            async move { axum::serve(listener, routes).await },
        ));
    let mut args = Args::local(0, dir.path())?;
    args.allow_local_sources = true;
    // Only the test catalog should be fetched, never external tracker lists.
    Store::open(dir.path(), false)?
        .save("settings", &json!({"UseTrackerMirrors": false}))
        .await?;
    let server = CrabServer::start(args.clone()).await?;
    let url = Url::parse(server.url())?;
    let client = Client::builder().no_proxy().build()?;
    let settings = url.join("settings")?;
    let configure = |suffix: &str, automatic: bool| {
        client.post(settings.clone()).json(&json!({
            "action": "set",
            "sets": {
                "EnableRutorSearch": true,
                "RutorAutoUpdate": automatic,
                "RutorURL": format!("{source}/{suffix}"),
            },
        }))
    };

    configure("ok", true).send().await?.error_for_status()?;
    let status = wait_for_index(&client, &url, false).await?;
    assert_eq!(status["bytes"], valid.len());
    assert_eq!(std::fs::read(&path)?, valid);
    configure("slow", true).send().await?.error_for_status()?;
    timeout(Duration::from_secs(3), pending.notified()).await?;
    let results: Value = client
        .get(url.join("search?query=First")?)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(results[0]["Year"], 2026);

    configure("broken", true).send().await?.error_for_status()?;
    wait_for_index(&client, &url, true).await?;
    assert_eq!(std::fs::read(&path)?, valid);
    assert!(!has_temporary_file(dir.path()));

    configure("ok", false).send().await?.error_for_status()?;
    client
        .post(url.join("rutor/update")?)
        .send()
        .await?
        .error_for_status()?;
    wait_for_index(&client, &url, false).await?;
    server.stop().await?;

    args.offline = true;
    let offline = CrabServer::start(args).await?;
    let url = Url::parse(offline.url())?;
    assert_eq!(
        client
            .post(url.join("rutor/update")?)
            .send()
            .await?
            .status(),
        400
    );
    offline.stop().await?;
    Ok(())
}
