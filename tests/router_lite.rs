#![cfg(feature = "router-lite")]

mod common;

use std::{path::Path, process::Command, time::Duration};

use anyhow::{Context, Result, ensure};
use common::{Seeder, data};
use crabserver::{
    CrabServer,
    config::{Args, MIB},
};
use reqwest::{
    Client, StatusCode, Url, header,
    multipart::{Form, Part},
};
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};
use zeroize::Zeroizing;

fn credentials(directory: &Path) -> Result<(Zeroizing<String>, Zeroizing<String>)> {
    let output = Command::new(env!("CARGO_BIN_EXE_crabserver"))
        .arg("--init-lite")
        .arg(directory)
        .output()?;
    ensure!(output.status.success(), "Lite initialization failed");
    let keys = Zeroizing::new(String::from_utf8(output.stdout)?);
    let read = |prefix| {
        keys.lines()
            .find_map(|line| line.strip_prefix(prefix))
            .map(|value| Zeroizing::new(value.to_owned()))
    };
    Ok((
        read("admin ").context("missing admin key")?,
        read("player ").context("missing player key")?,
    ))
}

fn client() -> Result<Client> {
    Ok(Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .build()?)
}

#[tokio::test]
async fn lite_requires_its_own_keys_and_restricts_management() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut args = Args::local(0, dir.path())?;
    args.offline = true;
    args.memory_mib = 256;
    args.max_readers = 32;
    assert!(CrabServer::start(args.clone()).await.is_err());
    let (admin, player) = credentials(dir.path())?;
    let server = CrabServer::start(args).await?;
    let base = Url::parse(server.url())?;
    let client = client()?;
    let version = base.join("version")?;
    let missing = client.get(version.clone()).send().await?;
    assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
    let wrong = client
        .get(version.clone())
        .basic_auth("admin", Some(player.as_str()))
        .send()
        .await?;
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
    let info: Value = client
        .get(version)
        .basic_auth("admin", Some(admin.as_str()))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(info["admin"], true);
    assert_eq!(info["lite"], true);
    assert_eq!(info["memory_mib"], 8);
    assert_eq!(info["max_readers"], 2);
    assert_eq!(info["connections_limit"], 6);
    assert_eq!(info["use_disk"], false);
    for route in ["dav/", "security", "msx/", "docs", "hls.min.js"] {
        let response = client
            .get(base.join(route)?)
            .basic_auth("admin", Some(admin.as_str()))
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{route}");
    }
    let settings = client
        .post(base.join("settings")?)
        .basic_auth("admin", Some(admin.as_str()))
        .json(&json!({"action": "set", "sets": {"UseDisk": true}}))
        .send()
        .await?;
    assert_eq!(settings.status(), StatusCode::FORBIDDEN);
    let remove = client
        .post(base.join("torrents")?)
        .basic_auth("player", Some(player.as_str()))
        .json(&json!({"action": "rem", "hash": "1".repeat(40)}))
        .send()
        .await?;
    assert_eq!(remove.status(), StatusCode::FORBIDDEN);
    server.stop().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lite_preload_hands_the_only_reader_to_playback() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (_, player) = credentials(dir.path())?;
    let seeder = Seeder::new(6 * MIB as usize + 11).await?;
    let mut args = Args::local(0, dir.path())?;
    args.offline = true;
    args.peer = vec![seeder.addr];
    args.max_readers = 1;
    args.memory_mib = 4;
    let server = CrabServer::start(args).await?;
    let base = Url::parse(server.url())?;
    let client = client()?;
    let auth =
        |request: reqwest::RequestBuilder| request.basic_auth("player", Some(player.as_str()));
    let form = Form::new().text("save", "true").part(
        "file",
        Part::bytes(seeder.torrent.to_vec()).file_name("test.torrent"),
    );
    let item: Value = auth(client.post(base.join("torrent/upload")?))
        .multipart(form)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let hash = item["hash"].as_str().context("missing info hash")?;
    let request = |action: &str| {
        let url = base
            .join(&format!("stream?link={hash}&index=1&{action}"))
            .unwrap();
        auth(client.get(url))
    };
    let ready: Value = timeout(Duration::from_secs(12), async {
        let mut action = "preload";
        loop {
            let item: Value = request(action)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            if !matches!(item["stat"].as_u64(), Some(1 | 2)) {
                break Ok::<_, anyhow::Error>(item);
            }
            sleep(Duration::from_millis(25)).await;
            action = "stat";
        }
    })
    .await??;
    assert_eq!(ready["preload_size"], 2 * MIB);
    assert_eq!(ready["piece_length"], 64 * 1024);
    for offset in [0, 5 * MIB, MIB] {
        let span = format!("bytes={offset}-{}", offset + 65535);
        let response = request("play").header(header::RANGE, span).send().await?;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.bytes().await?, data(offset as usize, 65536));
    }
    auth(client.post(base.join("torrents")?))
        .json(&json!({"action": "drop", "hash": hash}))
        .send()
        .await?
        .error_for_status()?;
    let info: Value = auth(client.get(base.join("version")?))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(info["cache_bytes"], 0);
    assert_eq!(info["reserved_bytes"], 0);
    server.stop().await?;
    seeder.session.stop().await;
    Ok(())
}
