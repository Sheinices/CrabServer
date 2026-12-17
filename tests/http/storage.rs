use std::{fs, path::Path};

use super::*;

const FILM: &str = "0123456789abcdef0123456789abcdef01234567";
const SERIES: &str = "89abcdef0123456789abcdef0123456789abcdef";

async fn selection(server: &Server) -> Result<Value> {
    Ok(server
        .client
        .get(server.url("/storage/settings"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

async fn mark(server: &Server, hash: &str, id: u32, time: f64) -> Result<()> {
    let request = json!({
        "action": "set",
        "hash": hash,
        "file_index": id,
        "timecode": time
    });
    server.post("/viewed", request).await?.error_for_status()?;
    Ok(())
}

fn read(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

#[tokio::test]
async fn upload_is_enabled_by_default_and_remembers_an_opt_out() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let server = Server::start(dir.path(), &[]).await?;
    let settings = server.query("/settings", json!({"action": "get"})).await?;
    assert_eq!(settings["DisableUpload"], false);
    assert_eq!(settings["UploadRateLimit"], 0);
    server
        .post(
            "/settings",
            json!({"action": "set", "sets": {"DisableUpload": true}}),
        )
        .await?
        .error_for_status()?;
    server.stop().await?;

    let server = Server::start(dir.path(), &[]).await?;
    assert!(server.app.library.settings().disable_upload);
    server
        .post("/settings", json!({"action": "def"}))
        .await?
        .error_for_status()?;
    assert!(!server.app.library.settings().disable_upload);
    server.stop().await?;
    Ok(())
}

#[tokio::test]
async fn switches_backends_without_losing_positions_or_settings() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let data = dir.path().join("crabserver-json");
    let history = data.join("viewed.json");
    let settings = data.join("settings.json");
    let server = Server::start(dir.path(), &[]).await?;
    assert_eq!(
        selection(&server).await?,
        json!({"settings":"redb", "viewed":"redb"})
    );
    assert!(!data.exists());
    for invalid in [
        json!({}),
        json!({"viewed":"unknown"}),
        json!({"abc":"json"}),
    ] {
        let response = server.post("/storage/settings", invalid).await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    server
        .post(
            "/settings",
            json!({
                "action": "set",
                "sets": {"TrackTimecode":true}
            }),
        )
        .await?
        .error_for_status()?;
    mark(&server, FILM, 1, 23.5).await?;
    mark(&server, SERIES, 3, 10.25).await?;
    let switch = json!({"settings":"json","viewed":"json"});
    assert_eq!(
        server.query("/storage/settings", switch.clone()).await?["status"],
        "ok"
    );
    assert_eq!(selection(&server).await?, switch);
    assert_eq!(read(&settings)?["BitTorr"]["TrackTimecode"], true);
    assert_eq!(read(&history)?[FILM]["1"], 23.5);

    server
        .post(
            "/settings",
            json!({
                "action":"set",
                "sets":{"PreloadCache":15}
            }),
        )
        .await?
        .error_for_status()?;
    assert_eq!(read(&settings)?["BitTorr"]["PreloadCache"], 15);
    let (a, b) = tokio::join!(
        mark(&server, SERIES, 2, 60.5),
        mark(&server, FILM, 1, 96.125)
    );
    a?;
    b?;
    assert_eq!(
        read(&history)?,
        json!({
            (FILM): {"1":96.125},
            (SERIES): {"2":60.5, "3":10.25}
        })
    );
    server
        .post(
            "/viewed",
            json!({
                "action":"rem",
                "hash": SERIES,
                "file_index": 3
            }),
        )
        .await?
        .error_for_status()?;
    assert_eq!(read(&history)?[SERIES], json!({"2":60.5}));
    server.stop().await?;

    let mut saved = read(&settings)?;
    saved["BitTorr"]["PreloadCache"] = json!(20);
    fs::write(&settings, serde_json::to_vec(&saved)?)?;
    fs::write(&history, serde_json::to_vec(&json!({(FILM): {"1":70.25}}))?)?;
    let server = Server::start(dir.path(), &[]).await?;
    assert_eq!(server.app.library.settings().preload_cache, 20);
    let viewed = server.query("/viewed", json!({"action":"list"})).await?;
    assert_eq!(
        viewed,
        json!([{"hash":FILM,"file_index":1,"timecode":70.25}])
    );

    server
        .client
        .post(server.url("/storage/settings"))
        .header(
            header::CONTENT_TYPE,
            "application/x-www-form-urlencoded; charset=UTF-8",
        )
        .body("settings=bbolt&viewed=redb")
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(
        selection(&server).await?,
        json!({"settings":"redb", "viewed":"redb"})
    );
    mark(&server, FILM, 1, 77.0).await?;
    assert_eq!(read(&history)?[FILM]["1"], 70.25);
    server.stop().await?;

    let server = Server::start(dir.path(), &["--rdb"]).await?;
    assert_eq!(server.app.library.settings().preload_cache, 20);
    assert_eq!(server.app.library.store.viewed(None)?[0].timecode, 77.0);
    assert_eq!(
        server.post("/storage/settings", switch).await?.status(),
        StatusCode::FORBIDDEN
    );
    server.stop().await
}

#[tokio::test]
async fn failed_json_write_and_corrupt_restart_leave_index_intact() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let server = Server::start(dir.path(), &[]).await?;
    server
        .query("/storage/settings", json!({"viewed":"json"}))
        .await?;
    mark(&server, FILM, 2, 0.0).await?;
    let file = dir.path().join("crabserver-json/viewed.json");
    fs::remove_file(&file)?;
    fs::create_dir(&file)?;
    assert!(mark(&server, FILM, 3, 0.0).await.is_err());
    assert_eq!(server.app.library.store.viewed(None)?.len(), 1);
    server.stop().await?;

    fs::remove_dir(&file)?;
    fs::write(file, b"{\"invalid\": {\"1\": -1}}")?;
    assert!(Server::start(dir.path(), &[]).await.is_err());
    let server = Server::start(dir.path(), &["--rdb"]).await?;
    assert_eq!(server.app.library.store.viewed(None)?[0].file_index, 2);
    server.stop().await
}
