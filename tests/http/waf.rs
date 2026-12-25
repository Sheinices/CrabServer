use super::*;
use axum::{Extension, extract::ConnectInfo};

async fn activity(server: &Server, suffix: &str) -> Result<Value> {
    let path = format!("/waf/activity{suffix}");
    let result = server
        .client
        .get(server.url(&path))
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(result.headers()[header::CACHE_CONTROL], "no-store");
    Ok(result.json().await?)
}

fn rules() -> Value {
    json!({"whitelist": "", "blacklist": "", "referers": ""})
}

#[tokio::test]
async fn permanent_sites_and_tenant_boundaries_apply_before_player_access() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let server = Server::start(dir.path(), &["--lan", "--ip", "127.0.0.1"]).await?;
    let mut config = rules();
    config["player_origins"] = json!("https://zorya-tv.pages.dev\nhttps://jac.red");
    config["whitelist"] = json!("127.0.0.1");
    let saved = server.query("/waf?checked=true", config).await?;
    let builtins = saved["builtin_domains"].as_array().unwrap();
    assert_eq!(builtins.len(), 33);
    assert!(
        builtins
            .windows(2)
            .all(|pair| pair[0].as_str() < pair[1].as_str())
    );
    assert!(!builtins.contains(&json!("jac.red")));
    for domain in builtins {
        let domain = domain.as_str().unwrap();
        for header in ["Origin", "Referer", "X-Lampa-Origin"] {
            let response = server
                .client
                .get(server.url("/echo"))
                .header(
                    header,
                    format!("https://play.{}.:8040/", domain.to_uppercase()),
                )
                .send()
                .await?;
            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "{header} {domain}"
            );
        }
    }
    for raw in [
        "lampa.click",
        "//lampa-alex.ru/index.html",
        "https://a.siaivo.tv:8040/a?b=1",
        "https://zorya-tv.duckdns.org",
    ] {
        let response = server
            .client
            .get(server.url("/echo"))
            .header("Origin", "https://jac.red")
            .header("X-Lampa-Origin", raw)
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{raw}");
    }
    for allowed in [
        "jac.red",
        "bylampa.online",
        "torrstream.online",
        "pages.dev",
        "host.pages.dev",
        "other.duckdns.org",
        "other.github.io",
        "notlampa.run",
        "netcraft.com.example.org",
        "notuspeh.my",
        "another.qzz.io",
    ] {
        server
            .client
            .get(server.url("/echo"))
            .header("Origin", "https://jac.red")
            .header("Referer", format!("https://{allowed}/"))
            .send()
            .await?
            .error_for_status()?;
    }
    let report = activity(&server, "?kind=denied&q=zorya-tv.duckdns.org").await?;
    let event = &report["events"][0];
    assert_eq!(event["site"]["header"], "x-lampa-origin");
    assert_eq!(event["site"]["rule"], "zorya-tv.duckdns.org");
    assert_eq!(event["reason"], "builtin_domain");
    server.query("/waf", rules()).await?;
    let response = server
        .client
        .get(server.url("/echo"))
        .header("Referer", "https://netcraft.com")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    server.stop().await
}

#[tokio::test]
async fn admin_journal_records_operations_and_never_uses_payloads_as_labels() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let server = Server::start(dir.path(), &["--lan", "--ip", "127.0.0.1"]).await?;
    let mut config = rules();
    config["protection"] = json!({
        "extra_traps": "/testing-private",
        "bot_categories": ["ai", "scanners"],
        "allow_agents": "test-helper",
        "deny_agents": "manual-test"
    });
    let config = server.query("/waf?checked=true", config).await?;
    for (key, value) in [
        ("extra_traps", json!("/")),
        ("trap_threshold", json!(130)),
        ("deny_agents", json!("bad\nx")),
        ("auth_threshold", json!(101)),
        ("journal", json!("invalid")),
        ("rate_limit", json!(1001)),
        ("ban_minutes", json!(0)),
        ("bot_categories", json!(["invalid"])),
    ] {
        let mut bad = config.clone();
        bad["protection"][key] = value;
        assert_eq!(
            server.post("/waf?checked=true", bad).await?.status(),
            StatusCode::BAD_REQUEST
        );
    }
    let saved = server.query("/waf", rules()).await?;
    assert_eq!(saved["protection"], config["protection"]);
    server.stop().await?;
    let server = Server::start(dir.path(), &["--lan", "--ip", "127.0.0.1"]).await?;
    let get = |path: &str| server.client.get(server.url(path));
    for path in ["/waf", "/waf/activity", "/waf/control"] {
        let response = get(path)
            .header("Origin", "https://lampa.mx")
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    }
    for (agent, status) in [
        ("Googlebot/2.1", 200),
        ("GPTBot/1", 403),
        ("GPTBot test-helper", 200),
        ("manual-test test-helper", 403),
        ("nuclei", 403),
        ("okhttp/4.0", 200),
    ] {
        assert_eq!(
            get("/echo")
                .header("User-Agent", agent)
                .send()
                .await?
                .status()
                .as_u16(),
            status
        );
    }
    let credentials = "redaction-SENSITIVE";
    let response = get("/testing-private/nested?token=redaction-SENSITIVE")
        .header(
            "Referer",
            "https://user:redaction-SENSITIVE@domain.example/token",
        )
        .header("X-Forwarded-For", "192.0.2.1")
        .header("User-Agent", credentials)
        .header("Cookie", credentials)
        .basic_auth("test", Some(credentials))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(response.bytes().await?.is_empty());
    let response = server
        .post("/torrents", json!({"action": credentials}))
        .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    get("/stream/redaction-SENSITIVE?link=redaction-SENSITIVE&play")
        .header("Range", "bytes=0-256")
        .send()
        .await?;
    server.query("/settings", json!({"action":"get"})).await?;
    let report = activity(&server, "").await?;
    assert!(!report.to_string().contains(credentials));
    assert_eq!(report["events"][0]["action"], "get");
    assert_eq!(report["events"][1]["route"], "/stream/{*file}");
    assert_eq!(report["events"][1]["action"], "play");
    assert_eq!(report["events"][1]["range"], true);
    assert!(report["events"][2]["action"].is_null());
    let trap = &report["events"][3];
    assert_eq!(trap["site"]["host"], "domain.example");
    assert_eq!(trap["ip"], "127.0.0.1");
    assert_eq!(trap["trap"], "/testing-private");
    assert_eq!(report["counts"]["traps"], 1);
    assert_eq!(report["counts"]["bots"], 4);
    assert_eq!(report["counts"]["playback"], 1);
    let agent = activity(&server, "?bot=openai").await?;
    assert_eq!(agent["events"].as_array().unwrap().len(), 2);
    assert_eq!(agent["agents"][0]["name"], "OpenAI");
    assert_eq!(agent["agents"][0]["denied"], 1);
    assert_eq!(agent["agents"][0]["category"], "ai");
    let site = activity(&server, "?site=DOMAIN.example.").await?;
    assert_eq!(site["events"].as_array().unwrap().len(), 1);
    assert_eq!(site["events"][0]["trap"], "/testing-private");
    assert_eq!(site["sites"][0]["name"], "lampa.mx");
    let captured = site["sites"]
        .as_array()
        .unwrap()
        .iter()
        .find(|group| group["name"] == "domain.example")
        .unwrap();
    assert_eq!(captured["traps"], 1);
    assert_eq!(report["bans"], json!([]));
    let page = activity(&server, "?limit=1").await?;
    assert_eq!(page["more"], true);
    assert_eq!(page["counts"], report["counts"]);
    let more = activity(
        &server,
        &format!("?before={}&limit=1", page["events"][0]["id"]),
    )
    .await?;
    assert_eq!(more["events"][0], report["events"][1]);
    for path in [
        "/waf/activity?limit=0",
        "/waf/activity?limit=201",
        "/waf/activity?kind=bogus",
    ] {
        assert_eq!(get(path).send().await?.status(), StatusCode::BAD_REQUEST);
    }
    for ip in [
        "127.0.0.1",
        "::ffff:127.0.0.1",
        "::1",
        "0.0.0.0",
        "224.1.1.1",
    ] {
        let response = server
            .post("/waf/control", json!({"action":"ban","ip":ip,"minutes":5}))
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    let mut config = saved;
    config["protection"]["journal"] = json!("security");
    server.query("/waf", config.clone()).await?;
    let events = activity(&server, "").await?;
    assert!(
        events["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["status"].as_u64().unwrap() >= 400 || e["client"]["category"].is_string())
    );
    assert_eq!(events["counts"]["traps"], 1);
    server
        .query("/waf/control", json!({"action":"clear"}))
        .await?;
    assert_eq!(activity(&server, "").await?["counts"]["total"], 0);
    config["protection"]["journal"] = json!("off");
    server.query("/waf", config).await?;
    assert_eq!(get("/.env").send().await?.status(), StatusCode::NOT_FOUND);
    assert_eq!(activity(&server, "").await?["counts"]["total"], 0);
    server.stop().await
}

// Simulate a remote peer only inside the test router. Production never
// accepts a client address from X-Forwarded-For or any other HTTP header.
async fn peer(server: &Server, addr: &str) -> Result<(String, JoinHandle<()>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let ip: std::net::SocketAddr = addr.parse()?;
    let router = server.app.router().layer(Extension(ConnectInfo(ip)));
    let stop = server.app.shutdown.clone();
    let task = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(stop.cancelled_owned())
            .await
            .unwrap();
    });
    Ok((base, task))
}

#[tokio::test]
async fn traps_bans_rate_and_manual_release_share_one_server() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let server = Server::start(dir.path(), &[]).await?;
    let (base, task) = peer(&server, "192.0.2.11:8086").await?;
    let ip = "192.0.2.11";
    let get = |path: &str| {
        server
            .client
            .get(format!("{base}{path}"))
            .header("X-Forwarded-For", "127.0.0.1")
    };
    assert_eq!(
        get("/waf/activity").send().await?.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        server
            .client
            .post(format!("{base}/waf/control"))
            .json(&json!({"action":"clear"}))
            .send()
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    for path in ["/.env", "/%252egit/HEAD", "/WP-admin"] {
        assert_eq!(get(path).send().await?.status(), StatusCode::NOT_FOUND);
    }
    let response = get("/echo").send().await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(
        response.headers()[header::RETRY_AFTER]
            .to_str()?
            .parse::<u64>()?
            > 0
    );
    let report = activity(&server, "?kind=traps&ip=192.0.2.11").await?;
    assert_eq!(report["bans"][0]["ip"], ip);
    assert_eq!(report["bans"][0]["reason"], "trap");
    assert_eq!(report["counts"]["traps"], 3);
    assert_eq!(report["events"][0]["auto_ban"], true);
    server
        .query("/waf/control", json!({"action":"clear"}))
        .await?;
    assert_eq!(activity(&server, "").await?["bans"][0]["ip"], ip);
    let unban = json!({"action":"unban","ip":ip});
    server.query("/waf/control", unban.clone()).await?;
    get("/echo").send().await?.error_for_status()?;
    server
        .query("/waf/control", json!({"action":"ban","ip":ip,"minutes":2}))
        .await?;
    assert_eq!(get("/echo").send().await?.status(), StatusCode::FORBIDDEN);
    let manual = activity(&server, "?q=192.0.2.11").await?;
    assert_eq!(manual["bans"][0]["reason"], "manual");
    assert_eq!(manual["events"][1]["action"], "ban");
    assert_eq!(manual["events"][1]["ip"], "127.0.0.1");
    assert_eq!(manual["events"][1]["target_ip"], ip);
    assert_eq!(manual["events"][1]["minutes"], 2);
    server.query("/waf/control", unban).await?;
    let released = activity(&server, "?q=192.0.2.11").await?;
    assert_eq!(released["events"][0]["action"], "unban");
    assert_eq!(released["events"][0]["target_ip"], ip);
    assert!(released["events"][0].get("minutes").is_none());
    let mut config = rules();
    config["protection"] = json!({"rate_limit":1,"traps":false});
    server.query("/waf?checked=true", config).await?;
    for _ in 0..2 {
        get("/echo").send().await?.error_for_status()?;
    }
    let limited = get("/echo").send().await?;
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(limited.headers()[header::RETRY_AFTER], "1");
    // Requests to a real stream route must reach the handler, even after
    // the API bucket was exhausted. A missing link gives 400, not a trap.
    let response = get("/stream/.env").send().await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        activity(&server, "?kind=playback").await?["events"][0]["route"],
        "/stream/{*file}"
    );
    server.stop().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn auth_challenges_dont_ban_players_but_repeated_wrong_credentials_do() -> Result<()> {
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("accs.db"), r#"{"owner":"secret-set"}"#)?;
    let server = Server::start(dir.path(), &["--httpauth"]).await?;
    let (base, task) = peer(&server, "192.0.2.12:34").await?;
    let mut config = rules();
    config["protection"] = json!({"auth_threshold":2});
    server
        .client
        .post(server.url("/waf?checked=true"))
        .basic_auth("owner", Some("secret-set"))
        .json(&config)
        .send()
        .await?
        .error_for_status()?;
    let get = || server.client.get(format!("{base}/version"));
    for _ in 0..3 {
        assert_eq!(get().send().await?.status(), StatusCode::UNAUTHORIZED);
    }
    get()
        .basic_auth("owner", Some("secret-set"))
        .send()
        .await?
        .error_for_status()?;
    for _ in 0..2 {
        let result = get()
            .basic_auth("forged", Some("secret-wrong"))
            .send()
            .await?;
        assert_eq!(result.status(), StatusCode::UNAUTHORIZED);
    }
    assert_eq!(get().send().await?.status(), StatusCode::FORBIDDEN);
    let report: Value = server
        .client
        .get(server.url("/waf/activity"))
        .basic_auth("owner", Some("secret-set"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(report["bans"][0]["reason"], "credentials");
    assert_eq!(report["events"][3]["account"], "owner");
    assert_eq!(report["clients"][0]["requests"], 7);
    assert!(!report.to_string().contains("secret-"));
    assert!(!report.to_string().contains("forged"));
    server.stop().await?;
    task.await?;
    Ok(())
}

#[tokio::test]
async fn indexing_instructions_are_independent_from_access_controls() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let server = Server::start(dir.path(), &[]).await?;
    let mut config = rules();
    config["protection"] = json!({
        "bot_categories": ["search"],
        "deny_agents": "ExplicitDeny"
    });
    let mut saved = server.query("/waf", config).await?;
    let robot = |path: &str| {
        server
            .client
            .get(server.url(path))
            .header("User-Agent", "Googlebot")
    };
    assert_eq!(robot("/echo").send().await?.status(), StatusCode::FORBIDDEN);
    let response = robot("/robots.txt").send().await?.error_for_status()?;
    assert_eq!(response.headers()["x-robots-tag"], "noindex, nofollow");
    assert_eq!(response.text().await?, "User-agent: *\nDisallow: /\n");
    let explicit = server
        .client
        .get(server.url("/robots.txt"))
        .header("User-Agent", "Googlebot ExplicitDeny")
        .send()
        .await?;
    assert_eq!(explicit.status(), StatusCode::FORBIDDEN);
    let site = robot("/robots.txt")
        .header("X-Lampa-Origin", "uspeh.my")
        .send()
        .await?;
    assert_eq!(site.status(), StatusCode::FORBIDDEN);

    saved["protection"]["robots_disallow"] = json!(false);
    server.query("/waf", saved).await?;
    let result = server.client.get(server.url("/robots.txt")).send().await?;
    assert_eq!(result.status(), StatusCode::NOT_FOUND);
    assert!(!result.headers().contains_key("x-robots-tag"));
    assert_eq!(robot("/echo").send().await?.status(), StatusCode::FORBIDDEN);
    server.stop().await
}

#[tokio::test]
async fn read_only_server_uses_persisted_rules_but_rejects_control() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let server = Server::start(dir.path(), &[]).await?;
    let mut config = rules();
    config["protection"] = json!({"deny_agents":"UntrustedTool"});
    server.query("/waf", config).await?;
    server.stop().await?;
    let server = Server::start(dir.path(), &["--rdb"]).await?;
    let response = server
        .client
        .get(server.url("/echo"))
        .header("User-Agent", "UntrustedTool")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        activity(&server, "").await?["events"][0]["reason"],
        "agent_rule"
    );
    let result = server
        .post("/waf/control", json!({"action":"clear"}))
        .await?;
    assert_eq!(result.status(), StatusCode::FORBIDDEN);
    server.stop().await
}
