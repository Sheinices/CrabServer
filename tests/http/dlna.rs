use super::*;
use crabserver::discovery::{CONNECTION, DIRECTORY};

impl Server {
    async fn soap(&self, service: &str, action: &str, body: &str) -> Result<Response> {
        let name = service.split(':').nth(3).unwrap();
        let reply = self
            .client
            .post(self.url(&format!("/dlna/{name}/control")))
            .header("Content-Type", "text/xml; charset=utf-8")
            .header("SOAPACTION", format!("\"{service}#{action}\""))
            .body(format!(
                r#"<?xml version="1.0"?>
                <s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">
                <s:Body><u:{action} xmlns:u="{service}">{body}</u:{action}></s:Body></s:Envelope>"#
            ))
            .send()
            .await?;
        Ok(reply)
    }

    async fn browse(&self, object: &str, start: usize, metadata: bool) -> Result<String> {
        let flag = if metadata {
            "BrowseMetadata"
        } else {
            "BrowseDirectChildren"
        };
        let request = format!(
            "<ObjectID>{object}</ObjectID><BrowseFlag>{flag}</BrowseFlag><Filter>*</Filter>
            <StartingIndex>{start}</StartingIndex><RequestedCount>1</RequestedCount><SortCriteria/>"
        );
        let response = self.soap(DIRECTORY, "Browse", &request).await?;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "{}",
            response.text().await?
        );
        Ok(quick_xml::escape::unescape(&response.text().await?)?.into_owned())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn discovers_categories_and_streams_didl_resource() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let seed = Seeder::from_files(vec![
        ("A.mp4", data(3, 104_863)),
        ("B.mp4", data(5, 85_971)),
        ("B.srt", b"captions".to_vec()),
    ])
    .await?;
    let server = Server::start(dir.path(), &["--peer", &seed.addr.to_string()]).await?;
    let device = server.url("/dlna/device.xml");
    let disabled = server.client.get(&device).send().await?;
    assert_eq!(disabled.status(), StatusCode::NOT_FOUND);
    server
        .post(
            "/settings",
            json!({
                "action": "set",
                "sets": {"EnableDLNA": true, "FriendlyName": "Crab & TV"}
            }),
        )
        .await?
        .error_for_status()?;
    let description = server
        .client
        .get(device)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    assert!(description.contains("<friendlyName>Crab &amp; TV</friendlyName>"));
    assert!(description.contains(&format!("uuid:{}", server.app.library.instance)));
    assert!(description.contains(DIRECTORY));
    assert!(description.contains(CONNECTION));

    let item = server.upload(seed.torrent.clone()).await?;
    let hash = item["hash"].as_str().unwrap();
    server
        .post(
            "/torrents",
            json!({
                "action": "set",
                "hash": hash,
                "title": "Семья & <друзья>",
                "category": "tv"
            }),
        )
        .await?
        .error_for_status()?;
    let root = server.browse("0", 0, false).await?;
    assert!(root.contains("id=\"%2FTR\""));
    let categories = server.browse("%2FTR", 0, false).await?;
    assert!(categories.contains("TV Shows"));
    let shows = server.browse("%2FTR%2Ftv", 0, false).await?;
    assert!(shows.contains(&format!("id=\"%2F{hash}\"")));
    assert!(shows.contains("Семья &amp; &lt;друзья&gt;"));
    let second = server.browse(&format!("%2F{hash}"), 1, false).await?;
    assert!(second.contains("<NumberReturned>1</NumberReturned>"));
    assert!(second.contains("<TotalMatches>2</TotalMatches>"));
    assert!(second.contains("B.mp4"));
    assert!(second.contains("http-get:*:video/mp4:DLNA.ORG_OP=01"));
    let meta = server.browse(&format!("%2F{hash}%2F2"), 0, true).await?;
    assert!(meta.contains("B.mp4"));
    let link = second
        .split_once("<res ")
        .unwrap()
        .1
        .split_once('>')
        .unwrap()
        .1;
    let url = quick_xml::escape::unescape(link.split_once("</res>").unwrap().0)?;
    let stream = server
        .client
        .get(url.as_ref())
        .header("Range", "bytes=17-2048")
        .header("getcontentFeatures.dlna.org", "1")
        .send()
        .await?;
    assert_eq!(stream.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(stream.headers()["transfermode.dlna.org"], "Streaming");
    assert!(stream.headers().contains_key("contentfeatures.dlna.org"));
    assert!(stream.bytes().await? == data(5 + 17, 2048 - 17 + 1));

    let invalid = server.soap(DIRECTORY, "DeleteObject", "").await?;
    assert_eq!(invalid.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(invalid.text().await?.contains("<errorCode>401</errorCode>"));
    let protocols = server.soap(CONNECTION, "GetProtocolInfo", "").await?;
    assert!(
        protocols
            .error_for_status()?
            .text()
            .await?
            .contains("video/mp4")
    );
    server.stop().await?;
    seed.session.stop().await;
    Ok(())
}
