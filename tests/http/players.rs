use super::*;

#[tokio::test]
async fn web_players_cannot_erase_the_library_or_history() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let site = "https://player.example";
    for args in [
        &[][..],
        &["--lan", "--ip", "127.0.0.1", "--player-origin", site],
        &["--origin", "*", "--allow-local-sources"],
    ] {
        let server = Server::start(dir.path(), args).await?;
        let hash = "a".repeat(40);
        let add = json!({"action": "add", "link": hash, "save_to_db": true});
        let player = |path| server.client.post(server.url(path)).header("Origin", site);
        player("/torrents")
            .json(&add)
            .send()
            .await?
            .error_for_status()?;
        let mark = json!({"action": "set", "hash": hash, "file_index": 1, "timecode": 30});
        player("/viewed")
            .json(&mark)
            .send()
            .await?
            .error_for_status()?;

        let remove = json!({"action": "rem", "hash": hash});
        let forget = json!({"action": "rem", "hash": hash, "file_index": -1});
        for (path, command) in [
            ("/torrents", &remove),
            ("/torrents", &json!({"action": "rem"})),
            (
                "/torrents",
                &json!({"action": "set", "hash": hash, "title": "Changed"}),
            ),
            ("/torrents", &json!({"action": "drop_active"})),
            ("/torrents", &json!({"action": "wipe"})),
            ("/viewed", &forget),
        ] {
            for content_type in ["text/plain", "application/json"] {
                let response = player(path)
                    .header(header::CONTENT_TYPE, content_type)
                    .body(command.to_string())
                    .send()
                    .await?;
                assert_eq!(
                    response.status(),
                    StatusCode::FORBIDDEN,
                    "{args:?} {command}"
                );
            }
        }
        for (name, value) in [
            ("Sec-Fetch-Site", "cross-site"),
            ("Sec-Fetch-Site", "same-site"),
            ("Sec-Fetch-Mode", "no-cors"),
            ("X-Lampa-Origin", site),
            ("Referer", "https://player.example/page"),
        ] {
            let response = server
                .client
                .post(server.url("/torrents"))
                .header(name, value)
                .json(&remove)
                .send()
                .await?;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{name} {value}");
        }
        let duplicate = server
            .client
            .post(server.url("/torrents"))
            .header(header::ORIGIN, &server.base)
            .header(header::ORIGIN, site)
            .json(&remove)
            .send()
            .await?;
        assert_eq!(duplicate.status(), StatusCode::FORBIDDEN);
        let list = json!({"action": "list"});
        let saved = server.query("/torrents", list.clone()).await?;
        assert_eq!(saved[0]["hash"], hash);
        assert_eq!(saved[0]["saved"], true);
        assert_eq!(server.query("/viewed", list).await?[0]["hash"], hash);

        // The panel and a native JSON client can still remove their entries.
        server
            .client
            .post(server.url("/viewed"))
            .header(header::ORIGIN, &server.base)
            .header("Sec-Fetch-Site", "same-origin")
            .json(&forget)
            .send()
            .await?
            .error_for_status()?;
        server
            .client
            .post(server.url("/torrents"))
            .json(&remove)
            .send()
            .await?
            .error_for_status()?;
        assert!(!server.app.library.contains(&hash));
        server.stop().await?;
    }
    Ok(())
}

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
    assert_eq!(version["web_players"], json!(["*"]));
    assert_eq!(version["allow_all_players"], true);

    for host in [
        "localhost:3000",
        "lampa.mx",
        "web.vokino.pro",
        "web.vokino.tv",
        "web.vokino.co",
        "prisma.ws",
        "prisma.kim",
        "prisma.rip",
        "babarga.ru",
        "bylampa.online",
        "torrstream.online:8090",
        "mirror.player.example:8099",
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
        "https://lampa.click",
        "https://mirror.lampa.click",
        "http://siaivo.tv:8090",
        "https://player.example/path",
        "https://user@player.example",
        "http://*.example",
        "file://player",
        "https://player.example https://other.example",
        "*",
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
        StatusCode::OK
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
    assert_eq!(response.status(), StatusCode::OK);
    local.stop().await
}

#[tokio::test]
async fn standalone_players_follow_changes_to_the_site_policy_immediately() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let server = Server::start(dir.path(), &[]).await?;
    let site = "https://watch.example";
    let get = |site: &str| {
        server
            .client
            .get(server.url("/echo"))
            .header("Origin", site)
    };
    let config = json!({"whitelist": "", "blacklist": "", "referers": "blocked.example"});
    let rules = "/waf?checked=true";
    let saved = server.query(rules, config.clone()).await?;
    assert_eq!(saved["allow_all_players"], true);
    assert_eq!(saved["strict_playback"], false);
    assert_eq!(saved["player_origins"], "");
    assert_eq!(get(site).send().await?.status(), StatusCode::OK);
    for denied in ["https://sub.blocked.example", "https://netcraft.com"] {
        assert_eq!(get(denied).send().await?.status(), StatusCode::FORBIDDEN);
    }

    let mut limited = config.clone();
    limited["allow_all_players"] = json!(false);
    limited["strict_playback"] = json!(true);
    server.query(rules, limited.clone()).await?;
    assert_eq!(get(site).send().await?.status(), StatusCode::FORBIDDEN);
    limited["player_origins"] =
        json!("watch.example\nmirror.example:8443\nblocked.example\nnetcraft.com");
    server.query(rules, limited.clone()).await?;
    for allowed in [site, "http://watch.example", "https://mirror.example:8443"] {
        assert_eq!(get(allowed).send().await?.status(), StatusCode::OK);
    }
    for denied in [
        "https://sub.watch.example",
        "https://mirror.example",
        "https://blocked.example",
        "https://netcraft.com",
        "https://prisma.ws",
        "https://lampa.mx",
        "https://web.vokino.tv",
    ] {
        assert_eq!(
            get(denied).send().await?.status(),
            StatusCode::FORBIDDEN,
            "{denied}"
        );
    }
    let saved = server.query(rules, config).await?;
    assert_eq!(saved["player_origins"], limited["player_origins"]);
    assert_eq!(saved["allow_all_players"], false);
    assert_eq!(saved["strict_playback"], true);
    for all in [false, true] {
        limited["allow_all_players"] = json!(all);
        server.query(rules, limited.clone()).await?;
        for (route, payload) in [
            ("/settings", json!({"action": "def"})),
            ("/gst/settings", json!({"config": {}})),
            ("/waf", limited.clone()),
            ("/auth/login", json!({})),
        ] {
            let response = server
                .client
                .post(server.url(route))
                .header("Origin", site)
                .json(&payload)
                .send()
                .await?;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{route}");
        }
    }
    server.stop().await?;
    let server = Server::start(dir.path(), &[]).await?;
    let saved = server
        .client
        .get(server.url("/waf"))
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert_eq!(saved["allow_all_players"], true);
    assert_eq!(saved["player_origins"], limited["player_origins"]);
    assert_eq!(saved["strict_playback"], true);
    server.stop().await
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
