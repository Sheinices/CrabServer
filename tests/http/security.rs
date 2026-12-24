use super::*;
use std::fs;

const OWNER: &str = "owner";
const PASSWORD: &str = "legacy-password";
const NEW: &str = "only-used-in-this-test";

async fn protected(dir: &tempfile::TempDir, options: &[&str]) -> Result<Server> {
    let path = dir.path().join("accs.db");
    if !path.exists() {
        fs::write(&path, serde_json::to_vec(&json!({(OWNER): PASSWORD}))?)?;
    }
    let mut args = vec!["--httpauth"];
    args.extend_from_slice(options);
    Server::start(dir.path(), &args).await
}

fn manage(server: &Server, body: Value) -> reqwest::RequestBuilder {
    server
        .client
        .post(server.url("/security"))
        .basic_auth(OWNER, Some(PASSWORD))
        .json(&body)
}

async fn change(server: &Server, body: Value) -> Result<Value> {
    let response = manage(server, body).send().await?.error_for_status()?;
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    Ok(response.json().await?)
}

async fn status(server: &Server) -> Result<Value> {
    let response = server
        .client
        .get(server.url("/security"))
        .basic_auth(OWNER, Some(PASSWORD))
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    Ok(response.json().await?)
}

async fn login(server: &Server, code: &str) -> Result<Response> {
    Ok(server
        .client
        .post(server.url("/auth/login"))
        .json(&json!({
            "name": OWNER, "password": PASSWORD, "code": code,
        }))
        .send()
        .await?)
}

fn cookie(response: &Response) -> String {
    let value = response.headers()[header::SET_COOKIE].to_str().unwrap();
    assert!(value.contains("HttpOnly") && value.contains("SameSite=Strict"));
    value.split(';').next().unwrap().into()
}

#[tokio::test]
async fn only_a_configured_proxy_can_supply_a_single_client_address() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let remote = "192.0.2.42";
    let local = "127.0.0.1";
    for trusted in [false, true] {
        let options = ["--trusted-proxy", local];
        let server = protected(&dir, if trusted { &options } else { &[] }).await?;
        for (addresses, expected) in [
            (vec![], local),
            (vec![remote], if trusted { remote } else { local }),
            (
                vec!["::ffff:192.0.2.42"],
                if trusted { remote } else { local },
            ),
            (
                vec!["2001:db8::1"],
                if trusted { "2001:db8::1" } else { local },
            ),
            (vec![remote, "192.0.2.18"], local),
            (vec!["192.0.2.42,192.0.2.18"], local),
            (vec!["::1"], local),
        ] {
            let get = |path: &str| {
                let mut request = server
                    .client
                    .get(server.url(path))
                    .basic_auth(OWNER, Some(PASSWORD));
                for &address in &addresses {
                    request = request.header("X-Real-IP", address);
                }
                request
            };
            let response = get("/security").send().await?.error_for_status()?;
            let report: Value = response.json().await?;
            let current = report["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["current"] == true)
                .unwrap();
            assert_eq!(current["ip"], expected);
            let response = get("/waf/activity").send().await?.error_for_status()?;
            let journal: Value = response.json().await?;
            assert_eq!(journal["current_ip"], expected);
        }
        server.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn waf_protects_the_current_administrator_behind_a_trusted_proxy() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let server = protected(&dir, &["--trusted-proxy", "127.0.0.1"]).await?;
    let admin = "192.0.2.42";
    let other = "192.0.2.43";
    for ip in [admin, other] {
        server
            .client
            .get(server.url("/echo"))
            .header("X-Real-IP", ip)
            .send()
            .await?
            .error_for_status()?;
    }

    let journal: Value = server
        .client
        .get(server.url("/waf/activity"))
        .basic_auth(OWNER, Some(PASSWORD))
        .header("X-Real-IP", admin)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let clients = journal["clients"].as_array().unwrap();
    for (ip, can_ban) in [(admin, false), (other, true)] {
        let visitor = clients.iter().find(|row| row["ip"] == ip).unwrap();
        assert_eq!(visitor["can_ban"], can_ban);
    }

    let post = |path: &str| {
        server
            .client
            .post(server.url(path))
            .basic_auth(OWNER, Some(PASSWORD))
            .header("X-Real-IP", admin)
    };
    for ip in [admin, "::ffff:192.0.2.42"] {
        let response = post("/waf/control")
            .json(&json!({"action": "ban", "ip": ip, "minutes": 5}))
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    let response = post("/waf?checked=true")
        .json(&json!({"whitelist": "", "blacklist": admin, "referers": ""}))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(response.text().await?.contains(admin));
    post("/waf?checked=true")
        .json(&json!({"whitelist": admin, "blacklist": "", "referers": ""}))
        .send()
        .await?
        .error_for_status()?;
    server.stop().await
}

#[tokio::test]
async fn migration_preserves_access_and_invalid_files_stay_untouched() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("accs.db");
    let bad = r#"{"alice":"old","bob":""}"#;
    fs::write(&path, bad)?;
    assert!(protected(&dir, &[]).await.is_err());
    assert_eq!(fs::read_to_string(&path)?, bad);
    fs::write(
        &path,
        serde_json::to_vec(&json!({(OWNER): PASSWORD, "two": PASSWORD}))?,
    )?;
    let server = protected(&dir, &[]).await?;
    let text = fs::read_to_string(&path)?;
    assert!(!text.contains(PASSWORD));
    let db: Value = serde_json::from_str(&text)?;
    assert!(
        db[OWNER]["password_hash"]
            .as_str()
            .unwrap()
            .starts_with("$argon2id$")
    );
    assert_ne!(db[OWNER]["password_hash"], db["two"]["password_hash"]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
    }
    assert_eq!(
        status(&server).await?["accounts"].as_array().unwrap().len(),
        2
    );
    server.stop().await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        protected(&dir, &[]).await?.stop().await?;
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
    }
    let server = protected(&dir, &["--rdb"]).await?;
    assert_eq!(status(&server).await?["writable"], false);
    assert_eq!(
        manage(&server, json!({"action":"remove","name":"two"}))
            .send()
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(fs::read_to_string(path)?, text);
    server.stop().await
}

#[tokio::test]
async fn roles_token_compatibility_and_immediate_revocation() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let server = protected(&dir, &[]).await?;
    let admin = |path| {
        server
            .client
            .get(server.url(path))
            .basic_auth(OWNER, Some(PASSWORD))
    };
    let result = manage(&server, json!({"action":"remove","name":OWNER}))
        .send()
        .await?;
    assert_eq!(result.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        admin("/security")
            .header("Sec-Fetch-Site", "cross-site")
            .send()
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    change(
        &server,
        json!({"action":"create","name":"tv","password":NEW}),
    )
    .await?;
    let issued = change(&server, json!({"action":"issue","name":"tv","label":"Зал"})).await?;
    let token = issued["token"].as_str().unwrap();
    let file = fs::read_to_string(dir.path().join("accs.db"))?;
    assert!(!file.contains(token) && !file.contains(NEW));
    let read = |path| server.client.get(server.url(path)).bearer_auth(token);
    let version = read("/version")
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    assert_eq!(version["role"], "viewer");
    assert_eq!(version["admin"], false);
    let basic = || {
        server
            .client
            .get(server.url("/version"))
            .basic_auth("tv", Some(token))
    };
    basic().send().await?.error_for_status()?;
    for path in ["/security", "/waf", "/shutdown", "/ssl/status"] {
        assert_eq!(
            read(path).send().await?.status(),
            StatusCode::FORBIDDEN,
            "{path}"
        );
    }
    for (path, action) in [
        ("/torrents", "add"),
        ("/torrents", "rem"),
        ("/settings", "set"),
        ("/viewed", "set"),
    ] {
        let response = server
            .client
            .post(server.url(path))
            .bearer_auth(token)
            .json(&json!({"action":action}))
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
    }
    let report = status(&server).await?;
    for private in [token, NEW, PASSWORD, "$argon2id$"] {
        assert!(!report.to_string().contains(private));
    }
    assert_eq!(
        manage(
            &server,
            json!({"action":"issue","name":"tv","role":"admin","label":"admin"})
        )
        .send()
        .await?
        .status(),
        StatusCode::FORBIDDEN
    );
    change(
        &server,
        json!({"action":"revoke","name":"tv","id":issued["id"]}),
    )
    .await?;
    assert_eq!(
        read("/version").send().await?.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(basic().send().await?.status(), StatusCode::UNAUTHORIZED);
    change(
        &server,
        json!({"action":"update","name":"tv","role":"user","max_streams":1,"disabled":false}),
    )
    .await?;
    let get = || {
        server
            .client
            .get(server.url("/version"))
            .basic_auth("tv", Some(NEW))
    };
    let info: Value = get().send().await?.error_for_status()?.json().await?;
    assert_eq!(info["role"], "user");
    let stop = || {
        server
            .client
            .post(server.url("/shutdown"))
            .json(&json!({"confirm": true}))
    };
    assert_eq!(stop().send().await?.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        stop().basic_auth("tv", Some(NEW)).send().await?.status(),
        StatusCode::FORBIDDEN
    );
    assert!(!server.app.shutdown.is_cancelled());
    change(
        &server,
        json!({"action":"update","name":"tv","role":"user","max_streams":1,"disabled":true}),
    )
    .await?;
    assert_eq!(get().send().await?.status(), StatusCode::UNAUTHORIZED);
    change(&server, json!({"action":"remove","name":"tv"})).await?;
    server.app.maintain().await;
    server.stop().await?;
    let server = protected(&dir, &[]).await?;
    let report = status(&server).await?;
    assert!(
        report["history"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["success"] == false)
    );
    assert_eq!(report["accounts"].as_array().unwrap().len(), 1);
    server.stop().await
}

fn current_code(secret: &str) -> String {
    use ring::hmac;
    use std::time::{SystemTime, UNIX_EPOCH};

    let counter = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        / 30;
    let secret = data_encoding::BASE32_NOPAD
        .decode(secret.as_bytes())
        .unwrap();
    let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, &secret);
    let bytes = hmac::sign(&key, &counter.to_be_bytes());
    let offset = (bytes.as_ref()[19] & 15) as usize;
    let value = u32::from_be_bytes(bytes.as_ref()[offset..offset + 4].try_into().unwrap());
    format!("{:06}", (value & 0x7fff_ffff) % 1_000_000)
}

#[tokio::test]
async fn second_factor_protects_basic_and_sessions_across_restart() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let server = protected(&dir, &[]).await?;
    let old = cookie(&login(&server, "").await?);
    let get = |value| {
        server
            .client
            .get(server.url("/security"))
            .header(header::COOKIE, value)
    };
    get(&old).send().await?.error_for_status()?;
    let setup = change(&server, json!({"action":"begin_totp","password":PASSWORD})).await?;
    assert!(setup["qr"].as_array().unwrap().len() > 20);
    let code = current_code(setup["secret"].as_str().unwrap());
    let activated = change(&server, json!({"action":"enable_totp","code":code})).await?;
    let recovery = activated["recovery_codes"][0].as_str().unwrap();
    assert_eq!(get(&old).send().await?.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        server
            .client
            .get(server.url("/version"))
            .basic_auth(OWNER, Some(PASSWORD))
            .send()
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let prompt = login(&server, "").await?;
    assert!(!prompt.headers().contains_key(header::SET_COOKIE));
    assert_eq!(prompt.json::<Value>().await?["second_factor"], true);
    assert_eq!(
        login(&server, &code).await?.status(),
        StatusCode::UNAUTHORIZED
    );
    let new = cookie(&login(&server, recovery).await?);
    get(&new).send().await?.error_for_status()?;
    let cross = server
        .client
        .post(server.url("/auth/logout"))
        .header(header::COOKIE, &new)
        .header("Origin", "https://wrong.example.org")
        .json(&json!({}))
        .send()
        .await?;
    assert_eq!(cross.status(), StatusCode::FORBIDDEN);
    get(&new).send().await?.error_for_status()?;
    server
        .client
        .post(server.url("/auth/logout"))
        .header(header::COOKIE, &new)
        .json(&json!({}))
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(get(&new).send().await?.status(), StatusCode::UNAUTHORIZED);
    server.stop().await?;
    let server = protected(&dir, &[]).await?;
    assert_eq!(
        login(&server, recovery).await?.status(),
        StatusCode::UNAUTHORIZED
    );
    let db = fs::read_to_string(dir.path().join("accs.db"))?;
    assert!(!db.contains(recovery));
    let unused = activated["recovery_codes"][1].as_str().unwrap();
    let active = cookie(&login(&server, unused).await?);
    let report = server
        .client
        .get(server.url("/security"))
        .header(header::COOKIE, &active)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    assert!(!report.contains(unused) && !report.contains(setup["secret"].as_str().unwrap()));
    server.stop().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn backend_can_issue_a_private_stream_for_a_different_player_ip() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let seed = Seeder::from_files(vec![
        ("A.mp4", data(0, 1024 * 1024)),
        ("B.mp4", data(97, 1024 * 1024)),
    ])
    .await?;
    let peer = seed.addr.to_string();
    let args = [
        "--peer",
        &peer,
        "--trusted-proxy",
        "127.0.0.1",
        "--public-url",
        "https://media.example.org",
    ];
    let server = protected(&dir, &args).await?;
    let backend = "192.0.2.10";
    let viewer = "198.51.100.11";
    let post = |path: &str| {
        server
            .client
            .post(server.url(path))
            .header("X-Real-IP", backend)
            .basic_auth(OWNER, Some(PASSWORD))
    };
    post("/settings")
        .json(&json!({"action": "set", "sets": {"TorrentDisconnectTimeout": 1}}))
        .send()
        .await?
        .error_for_status()?;
    let form = Form::new().part(
        "file",
        Part::bytes(seed.torrent.to_vec()).file_name("sample.torrent"),
    );
    let uploaded: Value = post("/torrent/upload")
        .multipart(form)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let hash = uploaded["hash"].as_str().unwrap();
    let add = post("/torrents")
        .json(&json!({"action": "add", "link": format!("magnet:?xt=urn:btih:{hash}")}))
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(add.headers()["x-crabserver-playback"], "ticket-v1");
    let direct = format!("/stream?link={hash}&index=1&play");
    let read = |path: &str, ip: &str| {
        server
            .client
            .get(server.url(path))
            .header("X-Real-IP", ip)
            .header("Range", "bytes=123-378")
    };
    let denied = StatusCode::UNAUTHORIZED;
    assert_eq!(read(&direct, viewer).send().await?.status(), denied);

    let issue = |ip: &str, index: usize| {
        post("/torrents").json(&json!({
            "action": "playlink",
            "hash": hash,
            "file_index": index,
            "player_ip": ip,
        }))
    };
    let response = issue(viewer, 1).send().await?.error_for_status()?;
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let link: Value = response.json().await?;
    assert_eq!(link["expires_in"], 120);
    let ticket = link["ticket"].as_str().unwrap();
    let url = format!("{direct}&ticket={ticket}");
    for (path, ip) in [
        (&direct, viewer),
        (&url, backend),
        (&url, "198.51.100.12"),
        (&url.replace("index=1", "index=2"), viewer),
        (&format!("{url}&save"), viewer),
        (&format!("{url}&ticket={ticket}"), viewer),
        (&format!("{direct}&ticket=invalid"), viewer),
        (&format!("/version?ticket={ticket}"), viewer),
    ] {
        assert_eq!(read(path, ip).send().await?.status(), denied);
    }

    let probe = server
        .client
        .head(server.url(&url))
        .header("X-Real-IP", viewer)
        .send()
        .await?;
    assert_eq!(probe.status(), StatusCode::OK);
    let part = read(&url, viewer).send().await?;
    assert_eq!(part.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(part.bytes().await?[..], data(123, 256));

    // A short peer timeout can free the cache before the next player request.
    // The same link must still work without another add or metadata lookup.
    assert!(server.app.library.engine.reserved_bytes() > 0);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    server.app.maintain().await;
    assert_eq!(server.app.library.engine.reserved_bytes(), 0);
    let resumed = read(&url, viewer).send().await?;
    assert_eq!(resumed.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(resumed.bytes().await?[..], data(123, 256));

    // Closing a separate HLS session may also release the idle cache.
    let library = &server.app.library;
    let active = library.active(hash).unwrap();
    library.release_idle(&active).await;
    drop(active);
    assert_eq!(library.engine.reserved_bytes(), 0);
    assert!(library.active(hash).is_some());

    // Independent viewers use the same backend account. The ordinary picker
    // only retains four selections and must not evict their links.
    for i in 1..=6 {
        issue(&format!("2001:db8::{i}"), 2)
            .send()
            .await?
            .error_for_status()?;
    }
    let seek = server
        .client
        .get(server.url(&url))
        .header("X-Real-IP", "::ffff:198.51.100.11")
        .header("Range", "bytes=4096-4351")
        .send()
        .await?;
    assert_eq!(seek.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(seek.bytes().await?[..], data(4096, 256));
    let log: Value = server
        .client
        .get(server.url("/waf/activity"))
        .basic_auth(OWNER, Some(PASSWORD))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert!(!log.to_string().contains(ticket));

    for (ip, index) in [("127.0.0.1", 1), ("0.0.0.0", 1), (viewer, 0), (viewer, 3)] {
        assert_eq!(
            issue(ip, index).send().await?.status(),
            StatusCode::BAD_REQUEST
        );
    }
    for enabled in [true, false] {
        post("/waf?checked=true")
            .json(&json!({
                "whitelist": "", "blacklist": "", "referers": "", "strict_playback": enabled,
            }))
            .send()
            .await?
            .error_for_status()?;
        if enabled {
            assert_eq!(
                issue(viewer, 1).send().await?.status(),
                StatusCode::FORBIDDEN
            );
        }
        assert_eq!(read(&url, viewer).send().await?.status(), denied);
    }
    // Revoking the links also releases the last metadata lease.
    let active = library.active(hash).unwrap();
    library.release_idle(&active).await;
    assert!(library.active(hash).is_none());
    drop(active);
    server.stop().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn backend_links_share_range_slots_and_follow_device_revocation() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let seed = Seeder::new(16 * MIB as usize + 457).await?;
    let peer = seed.addr.to_string();
    let args = [
        "--memory-mib",
        "2",
        "--peer",
        &peer,
        "--trusted-proxy",
        "127.0.0.1",
        "--public-url",
        "https://media.example.org",
    ];
    let server = protected(&dir, &args).await?;
    let form = Form::new().part(
        "file",
        Part::bytes(seed.torrent.to_vec()).file_name("sample.torrent"),
    );
    let uploaded: Value = server
        .client
        .post(server.url("/torrent/upload"))
        .basic_auth(OWNER, Some(PASSWORD))
        .multipart(form)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let hash = uploaded["hash"].as_str().unwrap();
    change(
        &server,
        json!({
            "action": "create",
            "name": "backend",
            "password": NEW,
            "role": "user",
            "max_streams": 1,
        }),
    )
    .await?;
    let device = change(
        &server,
        json!({
            "action": "issue",
            "name": "backend",
            "label": "Media service",
            "role": "user",
        }),
    )
    .await?;
    let viewer = change(
        &server,
        json!({
            "action": "issue",
            "name": "backend",
            "label": "TV",
            "role": "viewer",
        }),
    )
    .await?;
    let issue = |device: &Value, ip: &str| {
        server
            .client
            .post(server.url("/torrents"))
            .header("X-Real-IP", "192.0.2.10")
            .bearer_auth(device["token"].as_str().unwrap())
            .json(&json!({
                "action": "playlink",
                "hash": hash,
                "file_index": 1,
                "player_ip": ip,
            }))
    };
    let a = "2001:db8::11";
    let b = "198.51.100.12";
    assert_eq!(
        issue(&viewer, a).send().await?.status(),
        StatusCode::FORBIDDEN
    );
    let one: Value = issue(&device, a)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let two: Value = issue(&device, b)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let read = |ip: &str, item: &Value| {
        let token = item["ticket"].as_str().unwrap();
        let url = server.url(&format!("/stream?link={hash}&index=1&play&ticket={token}"));
        server.client.get(url).header("X-Real-IP", ip)
    };
    let first = read(a, &one).send().await?.error_for_status()?;
    let part = read(a, &one).header("Range", "bytes=0-31").send().await?;
    assert_eq!(part.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        read(b, &two).send().await?.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    change(
        &server,
        json!({
            "action": "revoke", "name": "backend", "id": device["id"],
        }),
    )
    .await?;
    assert_eq!(
        read(a, &one).send().await?.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        read(b, &two).send().await?.status(),
        StatusCode::UNAUTHORIZED
    );
    drop(first);
    server.stop().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn authenticated_picker_can_delegate_one_video_without_opening_the_api() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let seed = Seeder::from_files(vec![
        ("A.mp4", data(0, 1024 * 1024)),
        ("B.mp4", data(97, 1024 * 1024)),
    ])
    .await?;
    let peer = seed.addr.to_string();
    let args = ["--peer", &peer, "--trusted-proxy", "127.0.0.1"];
    let server = protected(&dir, &args).await?;
    let upload = Form::new().part(
        "file",
        Part::bytes(seed.torrent.to_vec()).file_name("episode.torrent"),
    );
    let owner = |path| {
        server
            .client
            .post(server.url(path))
            .basic_auth(OWNER, Some(PASSWORD))
    };
    let torrent: Value = owner("/torrent/upload")
        .multipart(upload)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let hash = torrent["hash"].as_str().unwrap();
    let direct = format!("/stream?link={hash}&index=1&play");
    let file = format!("/play/{hash}/1");
    let site = "https://mirror.example";
    let ip = "192.0.2.40";
    let play = |path: &str, address: &str, player: &str| {
        server
            .client
            .get(server.url(path))
            .header("X-Real-IP", address)
            .header("User-Agent", player)
            .header("Range", "bytes=123-378")
    };
    let app = |action| {
        owner("/torrents")
            .header("X-Real-IP", ip)
            .header("User-Agent", "WebView")
            .header("Origin", site)
            .json(&json!({"action":action, "hash":hash}))
    };
    let preload = |index: usize| {
        server
            .client
            .get(server.url(&format!("/stream?link={hash}&index={index}&preload")))
            .basic_auth(OWNER, Some(PASSWORD))
            .header("X-Real-IP", ip)
            .header("User-Agent", "WebView")
            .header("Origin", site)
    };
    let strict = |enabled| {
        owner("/waf?checked=true").json(&json!({
            "whitelist": "", "blacklist": "", "referers": "",
            "strict_playback": enabled,
        }))
    };
    let denied = StatusCode::UNAUTHORIZED;
    let no_auth = || play(&direct, ip, "ExoPlayer");
    app("list").send().await?.error_for_status()?;
    assert_eq!(no_auth().send().await?.status(), denied);
    let session = cookie(&login(&server, "").await?);
    let cookie_only = server
        .client
        .post(server.url("/torrents"))
        .header(header::COOKIE, &session)
        .header("Origin", site)
        .json(&json!({"action":"get", "hash":hash}))
        .send()
        .await?;
    assert_eq!(cookie_only.status(), denied);
    owner("/torrents")
        .json(&json!({"action": "get", "hash": hash}))
        .send()
        .await?
        .error_for_status()?;
    // The trusted proxy did not supply an address for either request.
    assert_eq!(
        server.client.get(server.url(&file)).send().await?.status(),
        denied
    );
    app("get").send().await?.error_for_status()?;
    assert_eq!(
        play(&file, "192.0.2.41", "ExoPlayer")
            .send()
            .await?
            .status(),
        denied
    );
    assert_eq!(
        no_auth()
            .header("Origin", "https://other.example")
            .send()
            .await?
            .status(),
        denied
    );
    assert_eq!(
        no_auth()
            .basic_auth(OWNER, Some("wrong"))
            .send()
            .await?
            .status(),
        denied
    );
    assert_eq!(
        no_auth()
            .header("Origin", "https://torrstream.online")
            .send()
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        no_auth()
            .header(header::COOKIE, "crab_session=expired")
            .send()
            .await?
            .status(),
        denied
    );
    // Players poll for buffer progress with the same get action used to
    // open a file list. It must not widen a selection made by preload.
    let second = format!("/play/{hash}/2");
    preload(1).send().await?.error_for_status()?;
    app("get").send().await?.error_for_status()?;
    assert_eq!(
        play(&second, ip, "ExoPlayer").send().await?.status(),
        denied
    );
    let response = no_auth()
        .header(header::COOKIE, "theme=dark")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.bytes().await?[..], data(123, 256));
    let seek = format!("/stream/A.mp4?link={hash}&index=1&play");
    let resumed = play(&seek, ip, "ExoPlayer")
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(resumed.bytes().await?[..], data(123, 256));
    // A separate probe and decoder can use different HTTP libraries in one app.
    for reader in ["ViMu", "okhttp/4.12", "Lavf/60"] {
        let part = play(&file, ip, reader).send().await?.error_for_status()?;
        assert_eq!(part.bytes().await?[..], data(123, 256));
    }
    assert_eq!(
        play(&file, ip, "extra reader").send().await?.status(),
        denied
    );
    for path in [
        "/version",
        "/waf",
        "/security",
        "/gst/settings",
        "/playlistall/all.m3u",
        &format!("/play/{hash}/2"),
        &format!("/play/{}/1", "a".repeat(40)),
        &format!("/stream?link={hash}&index=1&preload"),
        &format!("{direct}&save"),
        &format!("{direct}&index=2"),
        &format!("{direct}&link={}", "e".repeat(40)),
        &format!("/stream?link=magnet:?xt=urn:btih:{hash}&index=1&play"),
    ] {
        assert_eq!(
            play(path, ip, "ExoPlayer").send().await?.status(),
            denied,
            "{path}"
        );
    }

    // Warming the next episode should not invalidate a seek on the current one.
    preload(2).send().await?.error_for_status()?;
    app("get").send().await?.error_for_status()?;
    let resumed = no_auth().send().await?.error_for_status()?;
    assert_eq!(resumed.bytes().await?[..], data(123, 256));
    let next = play(&second, ip, "ExoPlayer")
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(next.bytes().await?[..], data(97 + 123, 256));
    assert_eq!(
        play(&second, "192.0.2.41", "ViMu").send().await?.status(),
        denied
    );

    strict(true).send().await?.error_for_status()?;
    assert_eq!(no_auth().send().await?.status(), denied);
    app("get").send().await?.error_for_status()?;
    assert_eq!(no_auth().send().await?.status(), denied);
    no_auth()
        .basic_auth(OWNER, Some(PASSWORD))
        .send()
        .await?
        .error_for_status()?;
    strict(false).send().await?.error_for_status()?;
    assert_eq!(no_auth().send().await?.status(), denied);
    app("get").send().await?.error_for_status()?;
    owner("/torrents")
        .header("X-Real-IP", ip)
        .header("User-Agent", "Another device")
        .header("Origin", site)
        .json(&json!({"action": "get", "hash": hash}))
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(no_auth().send().await?.status(), denied);
    strict(true).send().await?.error_for_status()?;
    strict(false).send().await?.error_for_status()?;
    app("get").send().await?.error_for_status()?;
    play(&file, ip, "ViMu").send().await?.error_for_status()?;
    app("drop").send().await?.error_for_status()?;
    assert_eq!(play(&file, ip, "ViMu").send().await?.status(), denied);
    server.stop().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stream_limit_groups_ranges_and_revocation_releases_the_slot() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let seed = Seeder::new(16 * MIB as usize + 457).await?;
    let peer = seed.addr.to_string();
    let server = protected(&dir, &["--memory-mib", "2", "--peer", &peer]).await?;
    let form = Form::new()
        .part(
            "file",
            Part::bytes(seed.torrent.to_vec()).file_name("test.torrent"),
        )
        .text("save", "true");
    let torrent: Value = server
        .client
        .post(server.url("/torrent/upload"))
        .basic_auth(OWNER, Some(PASSWORD))
        .multipart(form)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let hash = torrent["hash"].as_str().unwrap();
    change(
        &server,
        json!({"action":"create","name":"family","password":NEW,"max_streams":1}),
    )
    .await?;
    let a = change(
        &server,
        json!({"action":"issue","name":"family","label":"A"}),
    )
    .await?;
    let b = change(
        &server,
        json!({"action":"issue","name":"family","label":"B"}),
    )
    .await?;
    let url = server.url(&format!("/play/{hash}/1"));
    let get = |device: &Value| {
        server
            .client
            .get(&url)
            .bearer_auth(device["token"].as_str().unwrap())
    };
    server
        .client
        .post(server.url("/torrents"))
        .bearer_auth(a["token"].as_str().unwrap())
        .json(&json!({"action": "get", "hash": hash}))
        .send()
        .await?
        .error_for_status()?;
    let player = || {
        server
            .client
            .get(&url)
            .header("User-Agent", "External player")
    };
    let first = player().send().await?.error_for_status()?;
    assert_eq!(
        get(&a).header("Range", "bytes=0-31").send().await?.status(),
        StatusCode::PARTIAL_CONTENT
    );
    assert_eq!(
        get(&b).send().await?.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    change(
        &server,
        json!({"action":"revoke","name":"family","id":a["id"]}),
    )
    .await?;
    assert_eq!(player().send().await?.status(), StatusCode::UNAUTHORIZED);
    let next = get(&b)
        .header("Range", "bytes=0-31")
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(next.bytes().await?.len(), 32);
    assert!(server.app.library.store.viewed(Some(hash))?.is_empty());
    assert!(
        first.bytes().await.is_err(),
        "revoked stream must stop early"
    );
    server.stop().await
}
