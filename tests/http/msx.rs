use super::*;

const ORIGIN: &str = "https://msx.benzac.de";

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn local_tv_catalog_opens_saved_media_and_restricts_management() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let payload = data(3, 104_863);
    let seed = Seeder::from_files(vec![
        ("A {color}.mp4", payload.clone()),
        ("B.wav", data(9, 20_347)),
        ("B.srt", b"captions".to_vec()),
    ])
    .await?;
    let server = Server::start(dir.path(), &["--msx", "--peer", &seed.addr.to_string()]).await?;
    let added = server.upload(seed.torrent.clone()).await?;
    let hash = added["hash"].as_str().unwrap();
    let get = |url: String| server.client.get(url).header("Origin", ORIGIN);
    let response = get(server.url("/msx/start.json")).send().await?;
    assert_eq!(
        response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        ORIGIN
    );
    let start: Value = response.json().await?;
    assert_eq!(start["name"], "CrabServer");
    let list = start["parameter"]
        .as_str()
        .unwrap()
        .strip_prefix("content:")
        .unwrap();
    assert_eq!(list, server.url("/msx/library.json"));
    let catalog: Value = get(list.into()).send().await?.json().await?;
    assert_eq!(catalog["items"][0]["title"], "Тест №1");
    let url = catalog["items"][0]["action"]
        .as_str()
        .unwrap()
        .strip_prefix("content:")
        .unwrap();
    assert_eq!(url, server.url(&format!("/msx/files/{hash}")));
    let files: Value = get(url.into()).send().await?.json().await?;
    assert_eq!(files["items"].as_array().unwrap().len(), 2);
    let video = &files["items"][0];
    assert_eq!(video["title"], "A color.mp4");
    let url = video["action"]
        .as_str()
        .unwrap()
        .strip_prefix("video:")
        .unwrap();
    let response = get(url.into())
        .header(header::RANGE, "bytes=17-116")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.bytes().await?[..], payload[17..117]);

    let saved: bool = get(server.url(&format!("/msx/trn?hash={hash}")))
        .send()
        .await?
        .json()
        .await?;
    assert!(saved);
    let label = server
        .query("/msx/trn", json!({"data": format!("info:{hash}")}))
        .await?;
    assert_eq!(label["response"]["status"], 200);
    assert_eq!(label["response"]["data"]["data"]["stampColor"], "msx-green");
    let denied = server
        .client
        .post(server.url("/msx/start.json"))
        .header("Origin", ORIGIN)
        .json("menu:https://example.invalid")
        .send()
        .await?;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let version: Value = get(server.url("/version"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(version["admin"], false);
    assert_eq!(
        get(server.url("/waf")).send().await?.status(),
        StatusCode::FORBIDDEN
    );
    let custom = "content:{PREFIX}{SERVER}/msx/library.json";
    assert!(
        server
            .post("/msx/start.json", json!(custom))
            .await?
            .status()
            .is_success()
    );
    server.stop().await?;

    let server = Server::start(dir.path(), &[]).await?;
    let response = server
        .client
        .get(server.url("/msx/start.json"))
        .header("Origin", ORIGIN)
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let start: Value = server
        .client
        .get(server.url("/msx/start.json"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(start["parameter"], custom);
    assert_eq!(
        server.post("/msx/start.json", json!("bad")).await?.status(),
        StatusCode::BAD_REQUEST
    );
    assert!(
        server
            .post("/msx/start.json", json!(""))
            .await?
            .status()
            .is_success()
    );
    server.stop().await?;
    seed.session.stop().await;
    Ok(())
}

#[tokio::test]
async fn metadata_proxy_requires_an_exact_origin_and_drops_credentials() -> Result<()> {
    use axum::{Router, body::Bytes, http::HeaderMap, response::Redirect, routing::get};

    let backend = Router::new()
        .route(
            "/menu",
            get(|| async { "menu" }).post(|headers: HeaderMap, data: Bytes| async move {
                axum::Json(json!({
                    "auth": headers.contains_key("authorization"),
                    "cookie": headers.contains_key("cookie"),
                    "language": headers["accept-language"].to_str().unwrap(),
                    "request": String::from_utf8_lossy(&data)
                }))
            }),
        )
        .route("/jump", get(|| async { Redirect::temporary("/menu") }))
        .route(
            "/html",
            get(|| async { axum::response::Html("<script>bad()</script>") }),
        )
        .route("/large", get(|| async { vec![1u8; 4 * 1024 * 1024 + 1] }));
    let socket = TcpListener::bind("127.0.0.1:0").await?;
    let upstream = format!("http://{}", socket.local_addr()?);
    let handle = tokio::spawn(async move { axum::serve(socket, backend).await });
    let dir = tempfile::tempdir()?;
    let disabled = Server::start(dir.path(), &["--msx"]).await?;
    for path in ["/msx/proxy", "/msx/imdb/tt0133093", "/files", "/files/"] {
        let response = disabled.client.get(disabled.url(path)).send().await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
    disabled.stop().await?;

    let server = Server::start(
        dir.path(),
        &[
            "--msx",
            "--allow-local-sources",
            "--msx-proxy-origin",
            &upstream,
        ],
    )
    .await?;
    let endpoint = url::Url::parse(&server.url("/msx/proxy"))?;
    let proxy = |target: &str, headers: &[&str]| {
        let mut uri = endpoint.clone();
        uri.query_pairs_mut().append_pair("url", target);
        for value in headers {
            uri.query_pairs_mut().append_pair("header", value);
        }
        uri
    };
    let get = |path: &str| {
        server
            .client
            .get(proxy(&format!("{upstream}{path}"), &[]))
            .header("Origin", ORIGIN)
    };
    let menu = get("/menu").send().await?.error_for_status()?;
    assert_eq!(menu.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], ORIGIN);
    assert_eq!(menu.text().await?, "menu");
    let result = server
        .client
        .post(proxy(
            &format!("{upstream}/menu"),
            &["Accept-Language: ru", "Content-Type: text/plain"],
        ))
        .header("Cookie", "secret=1")
        .header("Authorization", "Bearer credential")
        .header("Origin", ORIGIN)
        .body("request")
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    assert_eq!(
        result,
        json!({"auth": false, "cookie": false, "request": "request", "language": "ru"})
    );
    assert_eq!(get("/jump").send().await?.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        get("/large").send().await?.status(),
        StatusCode::BAD_GATEWAY
    );
    let html = get("/html").send().await?;
    assert!(
        html.headers()[header::CONTENT_TYPE]
            .to_str()?
            .starts_with("text/plain")
    );
    assert!(
        html.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()?
            .contains("sandbox")
    );

    let untrusted = server
        .client
        .get(proxy("https://example.org/", &[]))
        .send()
        .await?;
    assert_eq!(untrusted.status(), StatusCode::FORBIDDEN);
    for value in [
        "Authorization: secret",
        "Host: bad",
        "Cookie: user",
        "Accept: text\r\nX: value",
    ] {
        let denied = server
            .client
            .get(proxy(&format!("{upstream}/menu"), &[value]))
            .send()
            .await?;
        assert_eq!(denied.status(), StatusCode::BAD_REQUEST, "{value}");
    }
    server.stop().await?;
    handle.abort();
    Ok(())
}

#[cfg(feature = "msx-files")]
#[tokio::test]
async fn local_media_uses_a_scoped_directory_and_streams_exact_ranges() -> Result<()> {
    use std::fs;

    let dir = tempfile::tempdir()?;
    let share = tempfile::tempdir()?;
    let subdir = share.path().join("Музыка + кино");
    fs::create_dir(&subdir)?;
    let payload = data(7, 170_409);
    fs::write(subdir.join("Тест & {one}.mp4"), &payload)?;
    fs::write(subdir.join("song.flac"), &payload)?;
    fs::write(share.path().join("extra.mp4"), &payload)?;
    fs::write(share.path().join("hidden.html"), "<script>bad()</script>")?;
    fs::write(share.path().join(".private.mp4"), &payload)?;
    fs::write(dir.path().join("outside.mp4"), &payload)?;
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(dir.path(), share.path().join("linked"))?;
        std::os::unix::fs::symlink(
            dir.path().join("outside.mp4"),
            share.path().join("alias.mp4"),
        )?;
    }
    let source = share.path().to_str().unwrap();
    let args = ["--msx", "--msx-files", source];
    let server = Server::start(dir.path(), &args).await?;
    let get = |path| server.client.get(server.url(path));
    let admin = get("/files").send().await?.json::<String>().await?;
    assert_eq!(std::path::Path::new(&admin), share.path().canonicalize()?);
    let list = get("/files/").send().await?.text().await?;
    assert!(list.contains("Музыка + кино"));
    assert!(list.contains("extra.mp4"));
    for key in ["hidden.html", ".private.mp4", "alias.mp4", "linked"] {
        assert!(!list.contains(key), "{key}");
    }
    for path in [
        "/files/hidden.html",
        "/files/.private.mp4",
        "/files/%2E%2E%2Foutside.mp4",
        "/files/linked/outside.mp4",
        "/files/alias.mp4",
        "/files/..%5Coutside.mp4",
    ] {
        assert_eq!(
            get(path).send().await?.status(),
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    let query = |path| get(path).header("Origin", ORIGIN);
    assert_eq!(
        query("/files").send().await?.status(),
        StatusCode::FORBIDDEN
    );
    let catalog = query("/msx/library.json")
        .send()
        .await?
        .json::<Value>()
        .await?;
    let action = catalog["items"][0]["action"].as_str().unwrap();
    assert_eq!(action, format!("content:{}/msx/local/", server.base));
    let list = query("/msx/local/").send().await?.json::<Value>().await?;
    let url = list["items"][0]["action"]
        .as_str()
        .unwrap()
        .strip_prefix("content:")
        .unwrap();
    let folder = server
        .client
        .get(url)
        .header("Origin", ORIGIN)
        .send()
        .await?
        .json::<Value>()
        .await?;
    let files = folder["items"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    let url = files
        .iter()
        .find_map(|file| file["action"].as_str()?.strip_prefix("video:"))
        .unwrap();
    let head = server
        .client
        .head(url)
        .header("Origin", ORIGIN)
        .send()
        .await?;
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(
        head.headers()[header::CONTENT_LENGTH],
        payload.len().to_string()
    );
    let tag = head.headers()[header::ETAG].clone();
    let serve = || server.client.get(url).header("Origin", ORIGIN);
    let file = serve()
        .header(header::RANGE, "bytes=1357-140078")
        .send()
        .await?;
    assert_eq!(file.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(file.headers()[header::CONTENT_TYPE], "video/mp4");
    assert_eq!(file.bytes().await?[..], payload[1357..=140078]);
    let invalid = serve()
        .header(header::RANGE, "bytes=900000-")
        .send()
        .await?;
    assert_eq!(invalid.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    let multi = serve()
        .header(header::RANGE, "bytes=19-68,100-129")
        .send()
        .await?;
    assert_eq!(multi.status(), StatusCode::PARTIAL_CONTENT);
    let bytes = multi.bytes().await?;
    assert!(bytes.windows(50).any(|s| s == &payload[19..69]));
    assert!(bytes.windows(30).any(|s| s == &payload[100..130]));
    let cached = serve().header(header::IF_NONE_MATCH, tag).send().await?;
    assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);

    for invalid in [dir.path().to_str().unwrap(), "../", "linked", "extra.mp4"] {
        let response = server.post("/files", json!(invalid)).await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    server
        .post("/files", json!("Музыка + кино"))
        .await?
        .error_for_status()?;
    assert_eq!(
        get("/files/extra.mp4").send().await?.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get("/files/song.flac").send().await?.status(),
        StatusCode::OK
    );
    server.stop().await?;

    let server = Server::start(dir.path(), &args).await?;
    let get = |path| server.client.get(server.url(path));
    assert_eq!(
        get("/files/song.flac").send().await?.status(),
        StatusCode::OK
    );
    server.post("/files", json!("")).await?.error_for_status()?;
    assert_eq!(get("/files/").send().await?.status(), StatusCode::NOT_FOUND);
    server.stop().await?;

    let server = Server::start(dir.path(), &args).await?;
    let get = |path| server.client.get(server.url(path));
    assert_eq!(get("/files/").send().await?.status(), StatusCode::NOT_FOUND);
    server
        .post("/files", json!("."))
        .await?
        .error_for_status()?;
    assert_eq!(
        get("/files/extra.mp4").send().await?.status(),
        StatusCode::OK
    );
    server.stop().await?;

    assert!(
        Server::start(dir.path(), &["--msx-files", dir.path().to_str().unwrap()])
            .await
            .is_err()
    );
    Ok(())
}
