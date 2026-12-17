use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ring::digest::{SHA256, digest};

#[tokio::test]
async fn panel_links_to_the_repository_and_a_self_contained_guide() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let server = Server::start(dir.path(), &[]).await?;
    let get = |path| server.client.get(server.url(path));
    let panel = get("/").send().await?.error_for_status()?.text().await?;
    assert!(panel.contains(r#"href="/docs/""#));
    assert!(panel.contains(r#"href="https://github.com/Sheinices/CrabServer""#));
    assert!(panel.contains("PRISMA, Lampa, VoKino"));

    let response = get("/docs/").send().await?.error_for_status()?;
    let headers = response.headers();
    assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
    let policy = headers[header::CONTENT_SECURITY_POLICY]
        .to_str()?
        .to_owned();
    assert!(policy.contains("default-src 'none'"));
    assert!(!policy.contains("unsafe-inline"));

    let html = response.text().await?;
    assert_eq!(html, get("/docs").send().await?.text().await?);
    assert!(html.contains(r#"<article id="guide""#));
    assert!(html.contains(r#"<article id="usage""#));
    assert!(html.contains("Основной адрес сервера"));
    assert!(!html.contains("<script src="));
    assert!(!html.contains(" style=\""));
    for (tag, directive) in [("script", "script-src"), ("style", "style-src")] {
        let (_, block) = html.split_once(&format!("<{tag}>")).unwrap();
        let (body, _) = block.split_once(&format!("</{tag}>")).unwrap();
        let hash = STANDARD.encode(digest(&SHA256, body.as_bytes()));
        assert!(policy.contains(&format!("{directive} 'sha256-{hash}'")));
    }

    server.stop().await
}

#[tokio::test]
async fn guide_obeys_panel_authentication() -> Result<()> {
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("accs.db"), r#"{"example":"password"}"#)?;
    let server = Server::start(dir.path(), &["--httpauth"]).await?;
    for path in ["/docs", "/docs/"] {
        let get = || server.client.get(server.url(path));
        assert_eq!(get().send().await?.status(), StatusCode::UNAUTHORIZED);
        get()
            .basic_auth("example", Some("password"))
            .send()
            .await?
            .error_for_status()?;
    }
    server.stop().await
}
