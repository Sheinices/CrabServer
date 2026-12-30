use super::*;

#[test]
fn certificate_automation_is_enabled_by_default_and_can_be_disabled() {
    let args = ["crabserver", "--ssl"];
    assert!(Args::parse_from(args).auto_reload_certs);
    for (flag, enabled) in [
        ("--auto-reload-certs", true),
        ("--auto-reload-certs=true", true),
        ("--auto-reload-certs=false", false),
    ] {
        let parsed = Args::parse_from(args.into_iter().chain([flag, "--https-only"]));
        assert_eq!(parsed.auto_reload_certs, enabled);
        assert!(parsed.https_only);
    }
    assert!(Args::try_parse_from(["crabserver", "--auto-reload-certs"]).is_err());
    assert!(Args::try_parse_from(["crabserver", "--ssl", "--auto-reload-certs=bad"]).is_err());
}

#[test]
fn shared_player_port_requires_authenticated_direct_tls() {
    let valid = [
        "crabserver",
        "--ssl",
        "--httpauth",
        "--http-players",
        "192.0.2.5,198.51.100.0/24",
    ];
    let args = Args::try_parse_from(valid).unwrap();
    assert_eq!(args.http_players.len(), 2);
    assert_eq!(args.http_players[0].prefix_len(), 32);
    for conflict in ["--https-only", "--force-https", "--public-media"] {
        assert!(Args::try_parse_from(valid.into_iter().chain([conflict])).is_err());
    }
    assert!(
        Args::try_parse_from(valid.into_iter().chain(["--trusted-proxy", "127.0.0.1"])).is_err()
    );
    for missing in ["--ssl", "--httpauth"] {
        assert!(Args::try_parse_from(valid.into_iter().filter(|arg| *arg != missing)).is_err());
    }
    assert!(
        Args::try_parse_from(["crabserver", "--ssl", "--httpauth", "--http-players", "*"]).is_err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_port_serves_authenticated_players_and_an_https_only_panel() -> Result<()> {
    use crabserver::http::Servers;

    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("accs.db"), r#"{"owner":"test-only"}"#)?;
    let socket = TcpListener::bind("127.0.0.1:0").await?;
    let address = socket.local_addr()?;
    let http = format!("http://{address}");
    let https = format!("https://{address}");
    let origin = "https://mirror.player.example:8443";
    let args = Args::parse_from([
        "crabserver",
        "--offline",
        "--path",
        dir.path().to_str().unwrap(),
        "--ssl",
        "--httpauth",
        "--http-players",
        "0.0.0.0/0",
        "--sslport",
        &address.port().to_string(),
        "--public-url",
        "https://players.example.org:8091",
    ]);
    let app = App::new(Library::open(args)?)?;
    drop(socket);
    let mut servers = Servers::start(&app).await?;
    assert_eq!(servers.http_port, address.port());
    assert_eq!(servers.console, format!("{https}/"));
    let blocks = pem::parse_many(std::fs::read(dir.path().join("crabserver.pem"))?)?;
    let cert = blocks
        .iter()
        .find(|block| block.tag() == "CERTIFICATE")
        .unwrap();
    let client = Client::builder()
        .no_proxy()
        .tls_certs_only([reqwest::Certificate::from_der(cert.contents())?])
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(8))
        .build()?;
    let owner = |req: reqwest::RequestBuilder| req.basic_auth("owner", Some("test-only"));

    for (base, scheme, admin) in [(&http, "http", false), (&https, "https", true)] {
        let echo = client.get(format!("{base}/echo")).send().await?;
        assert_eq!(echo.text().await?, VERSION);
        let version = format!("{base}/version");
        assert_eq!(
            client.get(&version).send().await?.status(),
            StatusCode::UNAUTHORIZED
        );
        let info = owner(client.get(&version))
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        assert_eq!(info["admin"], admin);
        let media = owner(client.get(format!("{base}/mediabase")))
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        assert_eq!(
            media["base"],
            format!("{scheme}://players.example.org:8091")
        );
        let url = format!("{base}/torrents");
        let options = client
            .request(reqwest::Method::OPTIONS, &url)
            .header(header::ORIGIN, origin)
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .header(
                header::ACCESS_CONTROL_REQUEST_HEADERS,
                "authorization,content-type",
            )
            .send()
            .await?;
        assert_eq!(options.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            options.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            origin
        );
        let list = owner(client.post(&url))
            .header(header::ORIGIN, "http://prisma.ws")
            .json(&json!({"action":"list"}))
            .send()
            .await?;
        assert_eq!(list.status(), StatusCode::OK);
        for action in ["wipe", "rem", "drop_active"] {
            let change = owner(client.post(format!("{base}/torrents")))
                .header(header::ORIGIN, origin)
                .json(&json!({"action": action}))
                .send()
                .await?;
            assert_eq!(change.status(), StatusCode::FORBIDDEN);
        }
        let denied = client
            .get(&version)
            .header(header::ORIGIN, "https://lampa.click")
            .send()
            .await?;
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    }

    let probe = owner(client.get(&http)).send().await?;
    assert_eq!(probe.text().await?, VERSION);
    let browser = client
        .get(&http)
        .header(header::ACCEPT, "text/html")
        .send()
        .await?;
    assert_eq!(browser.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        browser.headers()[header::LOCATION],
        "https://players.example.org:8091/"
    );
    for path in [
        "login",
        "index.html",
        "auth/login",
        "security",
        "waf",
        "ssl/status",
        "shutdown",
    ] {
        let denied = owner(client.get(format!("{http}/{path}"))).send().await?;
        assert_eq!(denied.status(), StatusCode::FORBIDDEN, "{path}");
    }
    for (path, action) in [
        ("settings", "def"),
        ("torrents", "wipe"),
        ("torrents", "rem"),
        ("gst/settings", "set"),
    ] {
        let denied = owner(client.post(format!("{http}/{path}")))
            .json(&json!({"action": action}))
            .send()
            .await?;
        assert_eq!(denied.status(), StatusCode::FORBIDDEN, "{path}");
    }
    let login = client
        .post(format!("{https}/auth/login"))
        .json(&json!({"name":"owner", "password":"test-only"}))
        .send()
        .await?
        .error_for_status()?;
    let cookie = login.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .unwrap();
    for (base, status) in [(&https, StatusCode::OK), (&http, StatusCode::UNAUTHORIZED)] {
        let response = client
            .get(format!("{base}/version"))
            .header(header::COOKIE, cookie)
            .send()
            .await?;
        assert_eq!(response.status(), status);
    }
    let status = owner(client.get(format!("{https}/ssl/status")))
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    assert_eq!(status["http_players"], true);
    servers
        .control
        .graceful_shutdown(Some(Duration::from_secs(1)));
    while let Some(task) = servers.tasks.join_next().await {
        task??;
    }
    app.library.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn lan_guests_require_a_private_direct_player_network() -> Result<()> {
    let args = ["crabserver", "--ssl", "--httpauth", "--lan-guests=open"];
    assert!(Args::try_parse_from(args.into_iter().chain(["--lan"])).is_err());
    assert!(Args::try_parse_from(args.into_iter().chain(["--http-players=10.0.0.1"])).is_err());
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("accs.db"), r#"{"owner":"test-only"}"#)?;
    for subnet in [
        "0.0.0.0/0",
        "192.168.1.1/15",
        "10.0.0.0/7",
        "::1",
        "10.0.0.1,192.0.2.1",
    ] {
        let flags = ["--ip=127.0.0.1", "--lan", "--http-players", subnet];
        let options: Vec<_> = args[1..].iter().copied().chain(flags).collect();
        let Err(error) = Server::start(dir.path(), &options).await else {
            panic!("accepted guest network {subnet}");
        };
        assert!(error.to_string().contains("private IPv4"), "{error}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn password_free_players_can_stream_but_cannot_control_the_server() -> Result<()> {
    let seed = Seeder::new(1024 * 1024).await?;
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("accs.db"), r#"{"owner":"test-only"}"#)?;
    let origin = "https://prisma.ws";
    let server = Server::start(
        dir.path(),
        &[
            "--ssl",
            "--httpauth",
            "--lan",
            "--ip=127.0.0.1",
            "--http-players=192.168.88.1/24",
            "--lan-guests=players",
            "--player-origin",
            origin,
            "--peer",
            &seed.addr.to_string(),
        ],
    )
    .await?;
    let addr = "192.168.88.15:8080";
    let (http, player_task) = peer(&server, server.app.router(), addr).await?;
    let (panel, panel_task) = peer(&server, server.app.tls_router(), addr).await?;
    let client = &server.client;
    let version = format!("{http}/version");
    let probe = client
        .get(&http)
        .header(header::ORIGIN, origin)
        .send()
        .await?;
    assert_eq!(probe.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], origin);
    assert_eq!(probe.text().await?, VERSION);
    for (url, expected) in [
        (format!("{panel}/version"), StatusCode::UNAUTHORIZED),
        (format!("{http}/login"), StatusCode::FORBIDDEN),
        (format!("{http}/security"), StatusCode::FORBIDDEN),
        (server.url("/version"), StatusCode::FORBIDDEN),
    ] {
        let response = client
            .get(&url)
            .header("x-real-ip", "192.168.88.15")
            .send()
            .await?;
        assert_eq!(response.status(), expected, "{url}");
    }
    let foreign = client
        .get(&version)
        .header(header::ORIGIN, "https://outside.example")
        .send()
        .await?;
    assert_eq!(foreign.status(), StatusCode::FORBIDDEN);
    let invalid = client
        .get(&version)
        .basic_auth("owner", Some("wrong"))
        .send()
        .await?;
    assert_eq!(invalid.status(), StatusCode::UNAUTHORIZED);
    let form = Form::new()
        .part(
            "file",
            Part::bytes(seed.torrent.to_vec()).file_name("sample.torrent"),
        )
        .text("save", "true");
    let uploaded: Value = client
        .post(format!("{http}/torrent/upload"))
        .header(header::ORIGIN, origin)
        .multipart(form)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let hash = uploaded["hash"].as_str().unwrap();
    let command = |path: &str, body: Value| {
        client
            .post(format!("{http}/{path}"))
            .header(header::ORIGIN, origin)
            .json(&body)
    };
    let selected = command("torrents", json!({"action":"get","hash":hash}))
        .send()
        .await?;
    assert_eq!(selected.status(), StatusCode::OK);
    assert!(!selected.headers().contains_key("x-crabserver-playback"));
    let playback = client
        .get(format!("{http}/stream/Demo.mp4?link={hash}&index=1&play"))
        .header(header::RANGE, "bytes=101-1124")
        .send()
        .await?;
    assert_eq!(playback.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(playback.bytes().await?, data(101, 1024));
    for (path, action) in [
        ("torrents", "rem"),
        ("torrents", "wipe"),
        ("settings", "set"),
    ] {
        let denied = command(path, json!({"action":action,"hash":hash}))
            .send()
            .await?;
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    }
    assert!(server.app.library.contains(hash));
    server.stop().await?;
    player_task.await?;
    panel_task.await?;
    seed.session.stop().await;
    Ok(())
}

#[tokio::test]
async fn lan_player_origins_follow_waf_on_preflight_and_api_requests() -> Result<()> {
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("accs.db"), r#"{"owner":"test-only"}"#)?;
    let server = Server::start(
        dir.path(),
        &[
            "--ssl",
            "--httpauth",
            "--lan",
            "--ip=127.0.0.1",
            "--http-players=192.168.88.1/24",
            "--lan-guests=players",
        ],
    )
    .await?;
    let addr = "192.168.88.15:8080";
    let (http, player_task) = peer(&server, server.app.router(), addr).await?;
    let (panel, panel_task) = peer(&server, server.app.tls_router(), addr).await?;
    let client = &server.client;
    let preflight = |origin: &str| {
        client
            .request(reqwest::Method::OPTIONS, &http)
            .header(header::ORIGIN, origin)
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
            .header(
                header::ACCESS_CONTROL_REQUEST_HEADERS,
                "authorization,content-type,x-lampa-origin,x-requested-with",
            )
            .header("access-control-request-private-network", "true")
    };
    let probe = |origin: &str| client.get(&http).header(header::ORIGIN, origin);
    for origin in [
        "http://localhost:3000",
        "https://prisma.ws",
        "http://lampa.mx",
        "https://mirror.example:8443",
    ] {
        let response = preflight(origin).send().await?;
        assert_eq!(response.status(), StatusCode::NO_CONTENT, "{origin}");
        let headers = response.headers();
        assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], origin);
        assert_eq!(headers["access-control-allow-private-network"], "true");
        let allowed = headers[header::ACCESS_CONTROL_ALLOW_HEADERS].to_str()?;
        for header in [
            "Authorization",
            "Content-Type",
            "X-Lampa-Origin",
            "X-Requested-With",
        ] {
            assert!(
                allowed
                    .split(',')
                    .any(|name| name.trim().eq_ignore_ascii_case(header))
            );
        }
        let root = probe(origin).send().await?.error_for_status()?;
        assert_eq!(root.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], origin);
        assert_eq!(root.text().await?, VERSION);
    }

    let update = |allow_all: bool| {
        client
            .post(format!("{panel}/waf?checked=true"))
            .basic_auth("owner", Some("test-only"))
            .json(&json!({
                "whitelist": "",
                "blacklist": "",
                "referers": "blocked.example",
                "allow_all_players": allow_all,
                "player_origins": "https://prisma.ws",
            }))
    };
    update(true).send().await?.error_for_status()?;
    for origin in [
        "http://lampa.click",
        "https://sub.lampa.click",
        "https://blocked.example",
        "http://sub.blocked.example:3000",
        "null",
    ] {
        for request in [preflight(origin), probe(origin)] {
            let response = request.send().await?;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{origin}");
            let headers = response.headers();
            assert!(!headers.contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
        }
    }
    for name in ["X-Lampa-Origin", "Referer"] {
        let blocked = probe("https://prisma.ws")
            .header(name, "https://sub.blocked.example")
            .send()
            .await?;
        assert_eq!(blocked.status(), StatusCode::FORBIDDEN);
    }
    let local = "http://localhost:3000";
    let list = client
        .post(format!("{http}/torrents"))
        .header(header::ORIGIN, local)
        .json(&json!({"action": "list"}))
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(list.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], local);
    assert!(list.json::<Value>().await?.is_array());

    let admin = client
        .get(format!("{http}/security"))
        .header(header::ORIGIN, local)
        .send()
        .await?;
    assert_eq!(admin.status(), StatusCode::FORBIDDEN);

    update(false).send().await?.error_for_status()?;
    assert_eq!(
        preflight(local).send().await?.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        probe("https://prisma.ws").send().await?.status(),
        StatusCode::OK
    );
    server.stop().await?;
    player_task.await?;
    panel_task.await?;
    Ok(())
}

#[tokio::test]
async fn open_lan_panel_grants_viewing_only_and_respects_strict_playback() -> Result<()> {
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("accs.db"), r#"{"owner":"test-only"}"#)?;
    let server = Server::start(
        dir.path(),
        &[
            "--ssl",
            "--httpauth",
            "--lan",
            "--ip=127.0.0.1",
            "--http-players=10.4.0.1/24",
            "--lan-guests=open",
        ],
    )
    .await?;
    let addr = "10.4.0.22:8000";
    let (http, player_task) = peer(&server, server.app.router(), addr).await?;
    let (panel, panel_task) = peer(&server, server.app.tls_router(), addr).await?;
    let (outside, outside_task) = peer(&server, server.app.tls_router(), "10.4.1.22:8000").await?;
    let client = &server.client;
    let login = |request: reqwest::RequestBuilder| request.basic_auth("owner", Some("test-only"));
    let version = format!("{panel}/version");
    for (path, status) in [
        ("/", StatusCode::OK),
        ("/app.js", StatusCode::OK),
        ("/login", StatusCode::OK),
        ("/security", StatusCode::UNAUTHORIZED),
        ("/waf", StatusCode::UNAUTHORIZED),
        ("/dav/", StatusCode::UNAUTHORIZED),
    ] {
        let response = client.get(format!("{panel}{path}")).send().await?;
        assert_eq!(response.status(), status, "{path}");
    }
    let guest = client.get(&version).send().await?.json::<Value>().await?;
    assert_eq!(guest["role"], "viewer");
    assert_eq!(guest["admin"], false);
    assert!(guest["account"].is_null());
    assert!(guest["session"].is_null());
    assert_eq!(guest["lan_guest_players"], true);
    assert_eq!(guest["allow_all_players"], true);
    let owner = login(client.get(&version))
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert_eq!(owner["admin"], true);
    for (path, action, status) in [
        ("torrents", "summary", StatusCode::OK),
        ("torrents", "add", StatusCode::FORBIDDEN),
        ("torrents", "rem", StatusCode::FORBIDDEN),
        ("settings", "get", StatusCode::OK),
        ("settings", "set", StatusCode::FORBIDDEN),
    ] {
        let response = client
            .post(format!("{panel}/{path}"))
            .json(&json!({"action":action}))
            .send()
            .await?;
        assert_eq!(response.status(), status, "{action}");
    }
    let other = client
        .get(format!("{outside}/version"))
        .header("X-Forwarded-For", "10.4.0.22")
        .send()
        .await?;
    assert_eq!(other.status(), StatusCode::UNAUTHORIZED);
    login(client.post(format!("{panel}/waf?checked=true")))
        .json(&json!({
            "whitelist": "", "blacklist": "", "referers": "", "strict_playback": true,
        }))
        .send()
        .await?
        .error_for_status()?;
    for url in [version, format!("{http}/version")] {
        let denied = client.get(url).send().await?;
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    }
    server.stop().await?;
    player_task.await?;
    panel_task.await?;
    outside_task.await?;
    Ok(())
}

#[tokio::test]
async fn player_network_uses_the_direct_peer_and_requires_a_secure_public_url() -> Result<()> {
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("accs.db"), r#"{"owner":"test-only"}"#)?;
    let options = ["--ssl", "--httpauth", "--http-players", "192.0.2.10"];
    let server = Server::start(dir.path(), &options).await?;
    let denied = server
        .client
        .get(server.url("/echo"))
        .header("X-Real-IP", "192.0.2.10")
        .header("X-Forwarded-For", "192.0.2.10")
        .send()
        .await?;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    server.stop().await?;
    let mut invalid = options.to_vec();
    invalid.extend(["--public-url", "http://players.example.org"]);
    assert!(Server::start(dir.path(), &invalid).await.is_err());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn https_and_redirects_preserve_origin_and_queries() -> Result<()> {
    use crabserver::http::Servers;
    let dir = tempfile::tempdir()?;
    let socket = TcpListener::bind("127.0.0.1:0").await?;
    let http = socket.local_addr()?;
    let tls = TcpListener::bind("127.0.0.1:0").await?;
    let https = tls.local_addr()?;
    let args = Args::parse_from([
        "crabserver",
        "--offline",
        "--path",
        dir.path().to_str().unwrap(),
        "--ssl",
        "--port",
        &http.port().to_string(),
        "--sslport",
        &https.port().to_string(),
        "--force-https",
        "--http-media",
    ]);
    let app = App::new(Library::open(args)?)?;
    drop((socket, tls));
    let mut servers = Servers::start(&app).await?;
    let combined = std::fs::read(dir.path().join("crabserver.pem"))?;
    let blocks = pem::parse_many(&combined)?;
    let cert = blocks
        .iter()
        .find(|block| block.tag() == "CERTIFICATE")
        .unwrap();
    let client = Client::builder()
        .no_proxy()
        .tls_certs_only([reqwest::Certificate::from_der(cert.contents())?])
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(8))
        .build()?;
    let redirect = client
        .get(format!("http://{http}/echo?foo=1"))
        .send()
        .await?;
    assert_eq!(redirect.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        redirect.headers()[header::LOCATION],
        format!("https://{https}/echo?foo=1")
    );
    let echo = client.get(format!("https://{https}/echo")).send().await?;
    assert_eq!(echo.text().await?, VERSION);
    let public = client
        .get(format!("https://{https}/ssl/cert"))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    assert!(!public.contains("PRIVATE KEY"));
    assert_eq!(pem::parse(&public)?.contents(), cert.contents());
    let base = client
        .get(format!("https://{https}/mediabase"))
        .header("Origin", format!("https://{https}"))
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    assert_eq!(base["base"], format!("http://{http}"));
    let stream = client
        .get(format!("http://{http}/stream"))
        .header("Origin", format!("https://{https}"))
        .send()
        .await?;
    assert_eq!(stream.status(), StatusCode::BAD_REQUEST);
    for (path, expected) in [
        ("gst/settings", StatusCode::TEMPORARY_REDIRECT),
        ("gst/remove", StatusCode::TEMPORARY_REDIRECT),
        ("gst/echo", StatusCode::TEMPORARY_REDIRECT),
        ("gst/film/master.m3u8", StatusCode::NOT_FOUND),
        ("gst/film/seg/1.m4s", StatusCode::NOT_FOUND),
    ] {
        let response = client
            .get(format!("http://{http}/{path}"))
            .header("Origin", format!("https://{https}"))
            .send()
            .await?;
        assert_eq!(response.status(), expected, "{path}");
    }
    servers
        .control
        .graceful_shutdown(Some(Duration::from_secs(1)));
    while let Some(task) = servers.tasks.join_next().await {
        task??;
    }
    app.library.shutdown().await;
    Ok(())
}

fn pair_form(cert: &str, key: &str) -> Form {
    Form::new()
        .part("cert", Part::text(cert.to_owned()).file_name("server.crt"))
        .part("key", Part::text(key.to_owned()).file_name("server.key"))
}

async fn check_chain(address: &str, cert: &str) -> Result<()> {
    // A new connection must negotiate with the replacement certificate.
    let client = Client::builder()
        .no_proxy()
        .tls_certs_only([reqwest::Certificate::from_pem(cert.as_bytes())?])
        .timeout(Duration::from_secs(8))
        .build()?;
    let response = client
        .get(format!("{address}/ssl/cert"))
        .send()
        .await?
        .error_for_status()?;
    let result = response.text().await?;
    assert!(!result.contains("PRIVATE KEY"));
    assert_eq!(pem::parse_many(&result)?.len(), 1);
    assert_eq!(
        pem::parse(&result)?.contents(),
        pem::parse(cert)?.contents()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_certificate_changes_are_validated_and_persisted() -> Result<()> {
    use crabserver::http::Servers;
    let dir = tempfile::tempdir()?;
    let socket = TcpListener::bind("127.0.0.1:0").await?;
    let ssl_address = socket.local_addr()?;
    let https = format!("https://{ssl_address}");
    let args = Args::parse_from([
        "crabserver",
        "--offline",
        "--path",
        dir.path().to_str().unwrap(),
        "--ssl",
        "--port",
        "0",
        "--sslport",
        &ssl_address.port().to_string(),
    ]);
    let app = App::new(Library::open(args)?)?;
    drop(socket);
    let mut servers = Servers::start(&app).await?;
    let http = format!("http://127.0.0.1:{}", servers.http_port);
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(8))
        .build()?;
    let url = |suffix: &str| format!("{http}/ssl/{suffix}");
    let initial = client
        .get(url("cert"))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    check_chain(&https, &initial).await?;

    let generated = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
    let cert = generated.cert.pem();
    let key = generated.signing_key.serialize_pem();
    let mismatch = client
        .post(url("upload"))
        .multipart(pair_form(&initial, &key))
        .send()
        .await?;
    assert_eq!(mismatch.status(), StatusCode::BAD_REQUEST);
    check_chain(&https, &initial).await?;

    let uploaded = client
        .post(url("upload"))
        .multipart(pair_form(&format!("{cert}{key}"), &key))
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    assert_eq!(uploaded["cert"]["source"], "uploaded");
    assert_eq!(uploaded["cert_update"], "manual");
    assert_eq!(uploaded["http_port"], servers.http_port.to_string());
    assert_eq!(uploaded["cert"]["ips"], json!(["127.0.0.1"]));
    assert_eq!(uploaded["cert"]["sha256"].as_str().unwrap().len(), 64);
    assert!(!uploaded.to_string().contains("PRIVATE KEY"));
    check_chain(&https, &cert).await?;
    let regenerate = client.post(url("regenerate")).send().await?;
    assert_eq!(regenerate.status(), StatusCode::CONFLICT);
    check_chain(&https, &cert).await?;

    let restored = client
        .post(url("selfsigned"))
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    assert_eq!(restored["cert"]["source"], "self-signed");
    assert_eq!(restored["cert_update"], "renew");
    assert!(!dir.path().join("crabserver-uploaded.pem").exists());
    check_chain(&https, &initial).await?;
    let changed = client
        .post(url("regenerate"))
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    assert_ne!(changed["cert"]["sha256"], restored["cert"]["sha256"]);

    let path = dir.path().join("external.pem");
    std::fs::write(&path, format!("{cert}{key}"))?;
    let response = client
        .post(url("paths"))
        .json(&json!({"cert": path, "key": path}))
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    assert_eq!(response["cert"]["source"], "user");
    assert_eq!(response["cert_update"], "reload");
    let stored = app.library.store.load::<Value>("tls_source")?;
    assert_eq!(stored["user"]["key"], json!(path));
    check_chain(&https, &cert).await?;

    servers
        .control
        .graceful_shutdown(Some(Duration::from_secs(1)));
    while let Some(task) = servers.tasks.join_next().await {
        task??;
    }
    app.library.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn cannot_configure_a_disabled_listener() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let server = Server::start(dir.path(), &[]).await?;
    let response = server
        .client
        .get(server.url("/ssl/status"))
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert_eq!(response["enabled"], false);
    assert_eq!(response["cert_update"], "off");
    assert_eq!(response["cert"]["source"], "none");
    for path in ["regenerate", "paths", "selfsigned", "upload"] {
        let response = server.post(&format!("/ssl/{path}"), json!({})).await?;
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }
    let missing = server.client.get(server.url("/ssl/cert")).send().await?;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    server.stop().await
}
