use super::*;

#[tokio::test]
async fn openapi_tracks_the_active_server_without_exposing_credentials() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let server = Server::start(dir.path(), &[]).await?;
    server
        .post(
            "/settings",
            json!({
                "action": "set",
                "sets": {
                    "TMDBSettings": {"APIKey": "private-token"},
                    "MDNSHostname": "private-hostname",
                    "MDNSInterfaces": ["private-interface"]
                }
            }),
        )
        .await?
        .error_for_status()?;
    let fetch = |path| server.client.get(server.url(path));
    let spec = fetch("/openapi.json")
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    assert_eq!(
        spec,
        fetch("/swagger/doc.json")
            .send()
            .await?
            .json::<Value>()
            .await?
    );
    assert_eq!(spec["info"]["title"], "CrabServer");
    assert_eq!(spec["info"]["version"], env!("CARGO_PKG_VERSION"));
    let document = spec.to_string();
    for hidden in [
        "private-token",
        "private-hostname",
        "private-interface",
        dir.path().to_str().unwrap(),
    ] {
        assert!(!document.contains(hidden));
    }
    let routes = spec["paths"].as_object().unwrap();
    for path in [
        "/echo",
        "/stream",
        "/cache",
        "/settings",
        "/torrents",
        "/cast/open",
    ] {
        assert!(routes.contains_key(path), "{path}");
    }
    for path in [
        "/gst/echo",
        "/dav/{path}",
        "/dlna/device.xml",
        "/ssl/upload",
    ] {
        assert!(!routes.contains_key(path), "{path}");
    }
    let shutdown = &routes["/shutdown"];
    assert!(shutdown.get("get").is_none());
    let body = &shutdown["post"]["requestBody"]["content"]["application/json"]["schema"];
    assert_eq!(body["required"], json!(["confirm"]));
    assert_eq!(body["properties"]["confirm"]["enum"], json!([true]));
    let request =
        &routes["/torrents"]["post"]["requestBody"]["content"]["application/json"]["schema"];
    assert_eq!(request["required"], json!(["action"]));
    assert!(
        request["properties"]["action"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("add"))
    );
    let settings = &routes["/settings"]["post"]["requestBody"]["content"]["application/json"]["schema"]
        ["properties"];
    assert!(
        settings["action"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("discovery"))
    );
    assert_eq!(
        settings["sets"]["properties"]["MDNSInterfaces"]["type"],
        "array"
    );
    for (path, operations) in routes {
        for (verb, operation) in operations.as_object().unwrap() {
            assert!(operation["responses"].is_object(), "{verb} {path}");
            for part in path.split('/').filter(|p| p.starts_with('{')) {
                let key = part.trim_matches(['{', '}']);
                let parameters = operation["parameters"].as_array().unwrap();
                assert!(
                    parameters
                        .iter()
                        .any(|p| p["name"] == key && p["required"] == true && p["in"] == "path")
                );
            }
        }
    }
    let index = fetch("/swagger").send().await?.error_for_status()?;
    assert!(
        index.headers()["content-security-policy"]
            .to_str()?
            .contains("connect-src 'self'")
    );
    assert!(index.text().await?.contains("swagger-ui-bundle.js"));
    let script = fetch("/swagger/init.js").send().await?.text().await?;
    assert!(script.contains("validatorUrl: null"));
    assert!(script.contains("supportedSubmitMethods: []"));
    let bundle = fetch("/swagger/swagger-ui-bundle.js")
        .header("Accept-Encoding", "identity")
        .send()
        .await?;
    assert!(bundle.bytes().await?.len() > 100_000);
    server.stop().await?;

    std::fs::write(dir.path().join("accs.db"), r#"{"example":"password"}"#)?;
    let server = Server::start(dir.path(), &["--httpauth", "--webdav", "--ssl"]).await?;
    let get = || server.client.get(server.url("/openapi.json"));
    assert_eq!(get().send().await?.status(), StatusCode::UNAUTHORIZED);
    let doc = get()
        .basic_auth("example", Some("password"))
        .send()
        .await?
        .json::<Value>()
        .await?;
    assert!(doc["security"].is_array());
    assert!(
        doc["paths"]["/echo"]["get"]["security"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(doc["paths"].get("/cast/open").is_none());
    assert!(doc["paths"]["/dav/{path}"]["get"].is_object());
    assert!(doc["paths"]["/ssl/upload"]["post"].is_object());
    server.stop().await
}
