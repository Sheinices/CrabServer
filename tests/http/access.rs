use super::*;

#[tokio::test]
async fn shutdown_needs_an_explicit_admin_post_even_on_loopback() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let server = Server::start(dir.path(), &["--allow-local-sources", "--origin", "*"]).await?;
    let confirm = json!({"confirm": true});
    for path in ["/shutdown", "/shutdown?reason=test", "/shutdown/test"] {
        for method in [reqwest::Method::GET, reqwest::Method::HEAD] {
            let response = server
                .client
                .request(method, server.url(path))
                .send()
                .await?;
            assert!(response.status().is_client_error(), "{path}");
            assert!(!server.app.shutdown.is_cancelled());
        }
    }
    let import = server
        .post(
            "/torrents",
            json!({
                "action": "add",
                "link": server.url("/shutdown")
            }),
        )
        .await?;
    assert_eq!(import.status(), StatusCode::BAD_REQUEST);
    assert!(!server.app.shutdown.is_cancelled());
    let stop = || server.client.post(server.url("/shutdown"));
    for request in [
        stop(),
        stop()
            .header(header::CONTENT_TYPE, "text/plain")
            .body(confirm.to_string()),
        stop().json(&json!({})),
        stop().json(&json!({"confirm": false})),
        stop()
            .header("Origin", "https://player.example")
            .json(&confirm),
        stop().header("Origin", "null").json(&confirm),
        stop().header("Sec-Fetch-Site", "same-site").json(&confirm),
        stop()
            .header("Referer", "https://player.example/")
            .json(&confirm),
    ] {
        assert!(request.send().await?.status().is_client_error());
        assert!(!server.app.shutdown.is_cancelled());
    }
    server
        .client
        .get(server.url("/echo"))
        .send()
        .await?
        .error_for_status()?;
    stop()
        .header(header::ORIGIN, &server.base)
        .header("Sec-Fetch-Site", "same-origin")
        .json(&confirm)
        .send()
        .await?
        .error_for_status()?;
    assert!(server.app.shutdown.is_cancelled());
    server.stop().await
}

#[tokio::test]
async fn bonjour_settings_survive_restarts_without_saving_cli_overrides() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let server = Server::start(
        dir.path(),
        &["--mdns-hostname", "Cinema.local", "--mdns-interface", "en1"],
    )
    .await?;
    let options = server
        .query("/settings", json!({"action": "discovery"}))
        .await?;
    assert_eq!(options["fixed_hostname"], "cinema");
    assert_eq!(options["fixed_interfaces"], json!(["en1"]));
    assert_eq!(options["interfaces"], json!({}));
    assert!(
        options["default_hostname"]
            .as_str()
            .unwrap()
            .starts_with("crabserver-")
    );
    let sets = json!({
        "EnableBonjour": true,
        "MDNSHostname": "Room-TV.local",
        "MDNSInterfaces": ["en0", "en0"]
    });
    server
        .post("/settings", json!({"action": "set", "sets": sets}))
        .await?
        .error_for_status()?;
    let invalid = json!({"action": "set", "sets": {"MDNSHostname": "tv.example.org"}});
    assert_eq!(
        server.post("/settings", invalid).await?.status(),
        StatusCode::BAD_REQUEST
    );
    server.stop().await?;

    let server = Server::start(dir.path(), &[]).await?;
    let saved = server.query("/settings", json!({"action": "get"})).await?;
    assert_eq!(saved["EnableBonjour"], true);
    assert_eq!(saved["MDNSHostname"], "room-tv");
    assert_eq!(saved["MDNSInterfaces"], json!(["en0"]));
    let current = server
        .query("/settings", json!({"action": "discovery"}))
        .await?;
    assert_eq!(current["default_hostname"], options["default_hostname"]);
    assert!(current["fixed_hostname"].is_null());
    assert_eq!(current["fixed_interfaces"], json!([]));
    server.stop().await
}

#[tokio::test]
async fn tracker_mirrors_default_on_and_preserve_an_opt_out_until_reset() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let server = Server::start(dir.path(), &[]).await?;
    let current = server.query("/settings", json!({"action": "get"})).await?;
    assert_eq!(current["UseTrackerMirrors"], true);
    server
        .post(
            "/settings",
            json!({"action": "set", "sets": {"UseTrackerMirrors": false}}),
        )
        .await?
        .error_for_status()?;
    server.stop().await?;

    let server = Server::start(dir.path(), &[]).await?;
    let current = server.query("/settings", json!({"action": "get"})).await?;
    assert_eq!(current["UseTrackerMirrors"], false);
    server
        .post("/settings", json!({"action": "def"}))
        .await?
        .error_for_status()?;
    let reset = server.query("/settings", json!({"action": "get"})).await?;
    assert_eq!(reset["UseTrackerMirrors"], true);
    server.stop().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auth_origin_and_read_only() -> Result<()> {
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("accs.db"), r#"{"user":"demo"}"#)?;
    let server = Server::start(
        dir.path(),
        &["--httpauth", "--origin", "https://example.org"],
    )
    .await?;
    let url = server.url("/settings");
    let response = server.post("/settings", json!({"action": "get"})).await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let req = || {
        server
            .client
            .post(&url)
            .basic_auth("user", Some("demo"))
            .json(&json!({"action": "get"}))
    };
    assert_eq!(
        req()
            .header("Origin", "https://untrusted.invalid")
            .send()
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    let response = req().header("Origin", "https://example.org").send().await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "https://example.org"
    );
    let response = server
        .client
        .request(reqwest::Method::OPTIONS, &url)
        .header("Origin", "https://example.org")
        .header("Access-Control-Request-Method", "POST")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    server.stop().await?;
    let server = Server::start(dir.path(), &["--rdb"]).await?;
    let denied = server.post("/torrents", json!({"action": "wipe"})).await?;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let denied = server
        .client
        .post(server.url("/shutdown"))
        .json(&json!({"confirm": true}))
        .send()
        .await?;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert!(!server.app.shutdown.is_cancelled());
    server.stop().await?;
    Ok(())
}

#[tokio::test]
async fn restricts_administration_and_persists_filters() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let server = Server::start(
        dir.path(),
        &[
            "--lan",
            "--ip",
            "127.0.0.1",
            "--player-origin",
            "http://prisma.ws",
        ],
    )
    .await?;
    let filter = json!({
        "whitelist": "127.0.0.0/8",
        "blacklist": "192.168.10.2",
        "referers": "blocked.example"
    });
    let config = server.query("/waf", filter).await?;
    assert_eq!(config["warnings"], json!([]));
    for (whitelist, blacklist) in [
        ("192.0.2.0/24", ""),
        ("", "127.0.0.1"),
        ("", "192.0.2.1\nbad-ip"),
    ] {
        let invalid = json!({
            "whitelist": whitelist,
            "blacklist": blacklist,
            "referers": ""
        });
        let response = server.post("/waf?checked=true", invalid).await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let actual = server.client.get(server.url("/waf")).send().await?;
        assert_eq!(actual.json::<Value>().await?, config);
    }
    let url = server.url("/settings");
    let origin = "http://prisma.ws";
    let diagnostic = json!({
        "action": "stats",
        "hash": "0123456789abcdef0123456789abcdef01234567",
        "peers": true
    });
    let denied = server
        .client
        .post(server.url("/cache"))
        .header("Origin", origin)
        .json(&diagnostic)
        .send()
        .await?;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let denied = server
        .client
        .post(server.url("/tmdb/posters"))
        .header("Origin", origin)
        .json(&json!({"title": "Sample", "language": "en"}))
        .send()
        .await?;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let prism = |body: Value| {
        server
            .client
            .post(&url)
            .header("Origin", origin)
            .json(&body)
    };
    server
        .post(
            "/settings",
            json!({
                "action": "set",
                "sets": {
                    "DisableUpload": true,
                    "UseTrackerMirrors": false,
                    "TorrentsSavePath": "/private/example",
                    "TMDBSettings": {"APIKey": "hidden"}
                }
            }),
        )
        .await?
        .error_for_status()?;
    let denied = prism(json!({"action": "discovery"})).send().await?;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let mut fields = prism(json!({"action": "get"}))
        .send()
        .await?
        .json::<Value>()
        .await?;
    let defaults = prism(json!({"action": "defaults"}))
        .send()
        .await?
        .json::<Value>()
        .await?;
    for key in [
        "TMDBSettings",
        "TorrentsSavePath",
        "RemoveCacheOnDrop",
        "DisableUpload",
        "UploadRateLimit",
        "ForceEncrypt",
        "EnableDebug",
        "ResponsiveMode",
        "SmartStart",
        "TrackersListURL",
        "UseTrackerMirrors",
        "EnableWebTorrent",
        "WebTorrentSTUN",
        "MDNSHostname",
        "MDNSInterfaces",
        "RutorURL",
        "RutorAutoUpdate",
    ] {
        assert!(fields.get(key).is_none(), "{key}");
        assert!(defaults.get(key).is_none(), "{key}");
    }
    assert_eq!(defaults["LPDIPv6"], false);
    fields["ForceEncrypt"] = json!(true);
    fields["DisableUpload"] = json!(false);
    fields["ResponsiveMode"] = json!(true);
    fields["SmartStart"] = json!(true);
    assert_eq!(fields["DisablePEX"], false);
    fields["DisablePEX"] = json!(true);
    fields["CacheSize"] = json!(32 * MIB);
    fields["TorrentsSavePath"] = json!("/other/path");
    fields["UseTrackerMirrors"] = json!(true);
    fields["TrackersListURL"] = json!("https://example.org/trackers.txt");
    fields["MDNSHostname"] = json!("changed");
    fields["MDNSInterfaces"] = json!(["other"]);
    prism(json!({"action": "set", "sets": fields}))
        .send()
        .await?
        .error_for_status()?;
    let saved = server.query("/settings", json!({"action": "get"})).await?;
    assert_eq!(saved["CacheSize"], 32 * MIB);
    assert_eq!(saved["TMDBSettings"]["APIKey"], "hidden");
    assert_eq!(saved["TorrentsSavePath"], "/private/example");
    assert_eq!(saved["DisablePEX"], true);
    assert_eq!(saved["TrackersListURL"], "");
    assert_eq!(saved["MDNSHostname"], "");
    assert_eq!(saved["MDNSInterfaces"], json!([]));
    assert_eq!(saved["UseTrackerMirrors"], false);
    assert_eq!(saved["ForceEncrypt"], false);
    assert_eq!(saved["DisableUpload"], true);
    assert_eq!(saved["ResponsiveMode"], false);
    assert_eq!(saved["SmartStart"], false);
    server
        .post(
            "/settings",
            json!({"action": "set", "sets": {"ForceEncrypt": true}}),
        )
        .await?
        .error_for_status()?;
    let defaults = server
        .query("/settings", json!({"action": "defaults"}))
        .await?;
    assert_eq!(defaults["ForceEncrypt"], false);
    assert_eq!(defaults["DisableUpload"], false);
    assert_eq!(defaults["UseTrackerMirrors"], true);
    let saved = server.query("/settings", json!({"action": "get"})).await?;
    assert_eq!(saved["ForceEncrypt"], true);
    assert_eq!(saved["DisableUpload"], true);
    assert_eq!(saved["UseTrackerMirrors"], false);
    let response = server
        .client
        .post(server.url("/torrents"))
        .header("Origin", origin)
        .json(&json!({"action": "wipe"}))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = server
        .client
        .get(server.url("/shutdown"))
        .header("Sec-Fetch-Site", "cross-site")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let hash = "3".repeat(40);
    let external = server
        .client
        .get(server.url(&format!("/stream?link={hash}&save&play")))
        .header("Sec-Fetch-Site", "cross-site")
        .send()
        .await?;
    assert_eq!(external.status(), StatusCode::UNAUTHORIZED);
    assert!(!server.app.library.contains(&hash));
    server.stop().await?;

    let server = Server::start(
        dir.path(),
        &[
            "--ip",
            "127.0.0.1",
            "--public-url",
            "https://media.example.org",
        ],
    )
    .await?;
    let echo = server.url("/echo");
    let blocked = server
        .client
        .get(&echo)
        .header("Referer", "https://api.blocked.example/home")
        .send()
        .await?;
    assert_eq!(blocked.status(), StatusCode::FORBIDDEN);
    let allowed = server
        .client
        .get(&echo)
        .header("Referer", "https://allowed.example/home")
        .send()
        .await?;
    assert_eq!(allowed.status(), StatusCode::OK);
    let proxy = server
        .client
        .get(&echo)
        .header("Host", "media.example.org")
        .send()
        .await?;
    assert_eq!(proxy.status(), StatusCode::OK);
    let unexpected_host = server
        .client
        .get(echo)
        .header("Host", "unexpected.example")
        .send()
        .await?;
    assert_eq!(unexpected_host.status(), StatusCode::FORBIDDEN);
    server.stop().await
}
