use std::{net::Ipv4Addr, time::Duration};

use anyhow::Result;
use crabserver::{CrabServer, VERSION, config::Args};
use reqwest::{Client, Url};
use tokio::{net::TcpListener, time::timeout};

#[tokio::test]
async fn embedded_instance_releases_database_and_port_on_every_stop() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut args = Args::local(0, dir.path())?;
    args.offline = true;
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()?;
    for round in 0..4 {
        let mut server = CrabServer::start(args.clone()).await?;
        assert!(server.is_running());
        let url = Url::parse(server.url())?;
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        let port = url.port().unwrap();
        if args.port != 0 {
            assert_eq!(port, args.port);
        }
        args.port = port;
        let version = client
            .get(url.join("echo")?)
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;
        assert_eq!(version, VERSION);

        // A caller can race wait() against other events without losing
        // ownership of the task that drains all listeners on shutdown.
        assert!(
            timeout(Duration::from_millis(10), server.wait())
                .await
                .is_err()
        );
        if round % 2 == 0 {
            server.stop().await?;
        } else {
            client
                .get(url.join("shutdown")?)
                .send()
                .await?
                .error_for_status()?;
            timeout(Duration::from_secs(6), server.wait()).await??;
            assert!(!server.is_running());
        }
    }
    Ok(())
}

#[tokio::test]
async fn failed_bind_releases_storage_and_dropping_handle_closes_listener() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let occupied = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let addr = occupied.local_addr()?;
    let mut args = Args::local(addr.port(), dir.path())?;
    args.offline = true;
    assert!(CrabServer::start(args.clone()).await.is_err());
    drop(occupied);

    let server = CrabServer::start(args).await?;
    drop(server);
    timeout(Duration::from_secs(5), async {
        while TcpListener::bind(addr).await.is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn mobile_restart_waits_only_for_a_transient_database_lock() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut args = Args::local(0, dir.path())?;
    args.offline = true;
    args.embedded = Some(crabserver::config::Embedded::default());

    // A previous host may still be closing its file after TSStop returned.
    let path = dir.path().join("crabserver.redb");
    let previous = redb::Database::create(&path)?;
    let release = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(previous);
    });
    let server = CrabServer::start(args.clone()).await?;
    release.await?;
    server.stop().await?;

    // A different owner must not be displaced by the embedded server.
    let owner = redb::Database::open(&path)?;
    let result = timeout(Duration::from_secs(2), CrabServer::start(args.clone())).await?;
    let error = result.err().expect("concurrent database owner");
    assert!(matches!(
        error.downcast_ref::<redb::DatabaseError>(),
        Some(redb::DatabaseError::DatabaseAlreadyOpen)
    ));
    drop(owner);
    CrabServer::start(args).await?.stop().await
}
