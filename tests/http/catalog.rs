use std::collections::HashMap;

use axum::{Router, extract::Query, routing::get};
use crabserver::metainfo::torrent_envelope;
use tokio_util::task::AbortOnDropHandle;

use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn torznab_search_download_does_not_expose_the_api_key() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let url = format!("http://{address}/index");
    let router = Router::new()
        .route("/index/api", get(move |Query(params): Query<HashMap<String, String>>| async move {
            if params.get("apikey").map(String::as_str) != Some("fixture-key") {
                return "<error code=\"100\"/>".to_owned();
            }
            if params.get("t").map(String::as_str) == Some("caps") {
                return "<caps><searching/></caps>".to_owned();
            }
            assert_eq!(params["t"], "search");
            assert_eq!(params["q"], "Проверка");
            assert_eq!(params["cat"], "2000,5000");
            format!(
                r#"<rss xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel><item>
                    <title>Семейный архив</title><prowlarrindexer>Local</prowlarrindexer>
                    <enclosure url="http://{address}/test.torrent?apikey=fixture-key" length="1572864"/>
                    <torznab:attr name="seeders" value="15"/>
                </item></channel></rss>"#
            )
        }))
        .route("/test.torrent", get(|Query(params): Query<HashMap<String, String>>| async move {
            assert_eq!(params["apikey"], "fixture-key");
            torrent_envelope(b"d6:lengthi7e4:name8:Demo.mp412:piece lengthi16384e6:pieces20:12345678901234567890e", &[])
        }));
    let _tracker =
        AbortOnDropHandle::new(tokio::spawn(
            async move { axum::serve(listener, router).await },
        ));
    let server = Server::start(dir.path(), &["--allow-local-sources"]).await?;
    let tested = server
        .query(
            "/torznab/test",
            json!({
                "host": url,
                "key": "fixture-key"
            }),
        )
        .await?;
    assert_eq!(tested["success"], true);
    server
        .post(
            "/settings",
            json!({
                "action": "set",
                "sets": {
                    "EnableTorznabSearch": true,
                    "TorznabUrls": [{
                        "Host": url,
                        "Key": "fixture-key",
                        "Categories": "2000,5000",
                        "CatType": "manual"
                    }]
                }
            }),
        )
        .await?
        .error_for_status()?;
    let mut search = url::Url::parse(&server.url("/torznab/search/"))?;
    search.query_pairs_mut().append_pair("query", "Проверка");
    let hits = server
        .client
        .get(search)
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?;
    assert_eq!(hits[0]["Title"], "Семейный архив", "{hits}");
    assert_eq!(hits[0]["Seed"], 15);
    assert!(!hits.to_string().contains("fixture-key"));
    let token = hits[0]["Link"].as_str().unwrap();
    assert!(token.starts_with("crab://index/"));
    let item = server
        .query(
            "/torrents",
            json!({
                "action": "add",
                "link": token,
                "save_to_db": true
            }),
        )
        .await?;
    assert_eq!(item["file_stats"][0]["path"], "Demo.mp4");
    server.stop().await?;
    let server = Server::start(dir.path(), &[]).await?;
    let stale = server
        .post("/torrents", json!({"action": "add", "link": token}))
        .await?;
    assert_eq!(stale.status(), StatusCode::BAD_REQUEST);
    let local = server
        .query("/torznab/test", json!({"host": url, "key": "fixture-key"}))
        .await?;
    assert_eq!(local["success"], false);
    assert!(!local.to_string().contains("fixture-key"));
    server.stop().await
}
