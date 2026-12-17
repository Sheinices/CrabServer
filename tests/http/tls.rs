use super::*;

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
    assert_eq!(response["cert"]["source"], "none");
    for path in ["regenerate", "paths", "selfsigned", "upload"] {
        let response = server.post(&format!("/ssl/{path}"), json!({})).await?;
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }
    let missing = server.client.get(server.url("/ssl/cert")).send().await?;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    server.stop().await
}
