use super::*;

#[tokio::test]
async fn web_players_negotiate_their_api_without_changing_server_identity() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let server = Server::start(dir.path(), &["--lan", "--ip", "127.0.0.1"]).await?;
    let version = server
        .client
        .get(server.url("/version"))
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert_eq!(version["name"], "CrabServer");
    assert_eq!(version["lan"], true);
    assert_eq!(version["web_players"], json!(["Lampa", "VoKino", "PRISMA"]));

    for host in [
        "lampa.mx",
        "web.vokino.pro",
        "web.vokino.tv",
        "web.vokino.co",
        "prisma.ws",
        "prisma.kim",
    ] {
        for scheme in ["http", "https"] {
            let origin = format!("{scheme}://{host}");
            let get = |path| {
                server
                    .client
                    .get(server.url(path))
                    .header("Origin", &origin)
            };
            let echo = get("/echo").send().await?.error_for_status()?;
            assert_eq!(echo.headers()["x-crabserver-version"], VERSION);
            assert_eq!(echo.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], origin);
            let text = echo.text().await?;
            if host.starts_with("web.vokino.") {
                assert_eq!(text, format!("1.2 {VERSION}"));
            } else {
                assert_eq!(text, VERSION);
            }
            let preflight = server
                .client
                .request(reqwest::Method::OPTIONS, server.url("/settings"))
                .header("Origin", &origin)
                .header("Access-Control-Request-Method", "POST")
                .header(
                    "Access-Control-Request-Headers",
                    "X-Lampa-Origin, Content-Type",
                )
                .send()
                .await?;
            assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
            assert!(
                preflight.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS]
                    .to_str()?
                    .contains("X-Lampa-Origin")
            );

            let fields = server
                .client
                .post(server.url("/settings"))
                .header("Origin", &origin)
                .json(&json!({"action": "get"}))
                .send()
                .await?
                .error_for_status()?
                .json::<Value>()
                .await?;
            assert_eq!(fields["CacheSize"], 64 * MIB);
            assert!(fields.get("TMDBSettings").is_none());
            for path in [
                "/shutdown",
                "/waf",
                "/storage/settings",
                "/mcp",
                "/ssl/status",
            ] {
                assert_eq!(
                    get(path).send().await?.status(),
                    StatusCode::FORBIDDEN,
                    "{path}"
                );
            }
        }
    }

    for origin in [
        "https://web.vokino.pro.invalid",
        "http://lampa.mx:9090",
        "https://evil.lampa.mx",
        "https://lampa.click",
        "http://prisma.ws.invalid",
        "null",
    ] {
        let response = server
            .client
            .get(server.url("/echo"))
            .header("Origin", origin)
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{origin}");
    }
    let echo = server
        .client
        .get(server.url("/echo"))
        .header("Referer", "https://web.vokino.co/player")
        .send()
        .await?
        .text()
        .await?;
    assert_eq!(echo, format!("1.2 {VERSION}"));
    assert_eq!(
        server
            .client
            .get(server.url("/echo"))
            .send()
            .await?
            .text()
            .await?,
        VERSION
    );
    server.stop().await?;

    let legacy = Server::start(
        dir.path(),
        &["--prisma", "--compat-echo", "--ip", "127.0.0.1"],
    )
    .await?;
    let get = || legacy.client.get(legacy.url("/echo"));
    assert_eq!(get().send().await?.text().await?, format!("1.2 {VERSION}"));
    assert_eq!(
        get()
            .header("Origin", "http://prisma.ws")
            .send()
            .await?
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        get()
            .header("Origin", "http://lampa.mx")
            .send()
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    legacy.stop().await
}

#[tokio::test]
async fn exact_custom_web_players_obey_waf_and_do_not_gain_admin_rights() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let args = ["--lan", "--ip", "127.0.0.1"];
    let server = Server::start(dir.path(), &args).await?;
    let player = "https://player.example.org:8443";
    let rules = |origins: &str| {
        json!({
            "whitelist": "",
            "blacklist": "",
            "referers": "blocked.example.org",
            "player_origins": origins
        })
    };
    let config = format!("{player}/\nhttps://blocked.example.org");
    server
        .post("/waf?checked=true", rules(&config))
        .await?
        .error_for_status()?;
    for invalid in [
        "*",
        "null",
        "https://player.example.org/page",
        "https://user@player.example.org",
        "https://*.example.org",
    ] {
        let response = server.post("/waf?checked=true", rules(invalid)).await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{invalid}");
    }
    server.stop().await?;
    let server = Server::start(dir.path(), &args).await?;
    let get =
        |origin: &str, path: &str| server.client.get(server.url(path)).header("Origin", origin);
    assert_eq!(get(player, "/echo").send().await?.status(), StatusCode::OK);
    for origin in [
        "https://player.example.org",
        "http://player.example.org:8443",
        "https://blocked.example.org",
    ] {
        assert_eq!(
            get(origin, "/echo").send().await?.status(),
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        get(player, "/waf").send().await?.status(),
        StatusCode::FORBIDDEN
    );
    let response = get(player, "/echo")
        .header("X-Lampa-Origin", "https://blocked.example.org/")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    server.stop().await?;

    let local = Server::start(dir.path(), &[]).await?;
    let response = local
        .client
        .get(local.url("/echo"))
        .header("Origin", player)
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    local.stop().await
}

#[tokio::test]
async fn explicit_player_origins_do_not_enable_lan_or_other_apps() -> Result<()> {
    for invalid in [
        "https://",
        "http://@example.org",
        "https://%2A.example.org",
        "https://player.test:0",
        "https://player.test/..",
        "https://player.test?x",
        "https://player.test#section",
        "https://player.\ntest",
        "file://player",
    ] {
        let config = Args::try_parse_from(["crabserver", "--player-origin", invalid]);
        assert!(config.is_err(), "{invalid}");
    }
    let dir = tempfile::tempdir()?;
    let server = Server::start(
        dir.path(),
        &[
            "--player-origin",
            "https://LAMPA.mx:443/",
            "--player-origin",
            "http://[::1]:4000",
        ],
    )
    .await?;
    let get =
        |origin: &str, path: &str| server.client.get(server.url(path)).header("Origin", origin);
    for origin in ["https://lampa.mx", "http://[::1]:4000"] {
        let version = get(origin, "/version")
            .send()
            .await?
            .json::<Value>()
            .await?;
        assert_eq!(version["addresses"], json!(["127.0.0.1"]));
        assert_eq!(version["lan"], false);
        assert_eq!(version["admin"], false);
        assert_eq!(version["custom_web_player"], true);
        assert_eq!(
            get(origin, "/waf").send().await?.status(),
            StatusCode::FORBIDDEN
        );
    }
    for origin in ["https://web.vokino.pro", "http://lampa.mx", "http://[::1]"] {
        assert_eq!(
            get(origin, "/echo").send().await?.status(),
            StatusCode::FORBIDDEN
        );
    }
    server.stop().await
}
