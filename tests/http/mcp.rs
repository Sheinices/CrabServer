use super::*;

fn catalog_fixture(name: &str, files: &[(&str, usize)]) -> bytes::Bytes {
    let mut info = "d5:filesl".to_owned();
    for (file, size) in files {
        info.push_str(&format!("d6:lengthi{size}e4:pathl{}:{file}ee", file.len()));
    }
    info.push_str(&format!(
        "e4:name{}:{name}12:piece lengthi65536e6:pieces20:01234567890123456789e",
        name.len()
    ));
    crabserver::metainfo::torrent_envelope(info.as_bytes(), &[])
}

impl Server {
    async fn call(&self, name: &str, arguments: Value) -> Result<Value> {
        let response = self
            .query(
                "/mcp",
                json!({
                    "jsonrpc": "2.0",
                    "method": "tools/call",
                    "id": 55,
                    "params": {"name": name, "arguments": arguments}
                }),
            )
            .await?;
        assert_eq!(response["result"]["isError"], false, "{response}");
        Ok(response["result"]["structuredContent"].clone())
    }
}

#[tokio::test]
async fn mcp_library_positions_paging_and_episode_selection() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let server = Server::start(dir.path(), &[]).await?;
    let tools = server
        .query(
            "/mcp",
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        )
        .await?;
    assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 14);
    let unknown = server
        .query(
            "/mcp",
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "shutdown", "arguments": {}}
            }),
        )
        .await?;
    assert_eq!(unknown["error"]["code"], -32602);
    server
        .post(
            "/settings",
            json!({"action": "set", "sets": {"TrackTimecode": true}}),
        )
        .await?
        .error_for_status()?;
    let show = server
        .upload(catalog_fixture(
            "Самоцветы",
            &[
                ("S01E10.mkv", 9900),
                ("S01E02.mkv", 8100),
                ("S01E02.rus.srt", 700),
                ("sample.mp4", 1010),
            ],
        ))
        .await?;
    let movie = server
        .upload(catalog_fixture("Планета", &[("Planet.mp4", 8500)]))
        .await?;
    let tv = &show["hash"];
    let film = &movie["hash"];
    server
        .call(
            "update_torrent",
            json!({"hash": tv, "title": "Самоцветы", "category": "tv"}),
        )
        .await?;
    server
        .call(
            "update_torrent",
            json!({"hash": film, "title": "Планета", "category": "movie"}),
        )
        .await?;
    server
        .call(
            "mark_viewed",
            json!({"hash": tv, "file_index": 1, "timecode": 81.5}),
        )
        .await?;
    server.call("drop_torrent", json!({"hash": tv})).await?;

    let paged = server.call("list_torrents", json!({"limit": 1})).await?;
    assert_eq!(paged["total_count"], 2);
    assert_eq!(paged["has_more"], true);
    assert_eq!(paged["next_offset"], 1);
    let tv_items = server
        .call("list_torrents", json!({"category": "tv"}))
        .await?;
    let next = server
        .call("get_next_unwatched", json!({"query": "самоцвет"}))
        .await?;
    assert_eq!(next["hash"], tv_items["torrents"][0]["hash"]);
    let show = server
        .call("get_torrent", json!({"hash": next["hash"]}))
        .await?;
    let watched = server.call("list_viewed", json!({"hash": tv})).await?;
    let film_items = server
        .call("list_torrents", json!({"category": "movie"}))
        .await?;
    let film = film_items["torrents"][0]["hash"].clone();
    let movie = server.call("get_torrent", json!({"hash": film})).await?;
    let play = server
        .call("get_play_url", json!({"hash": film, "file_index": 1}))
        .await?;
    let playlist = server
        .call("get_playlist_url", json!({"category": movie["category"]}))
        .await?;
    let watched_id = watched["viewed"][0]["file_index"].as_u64().unwrap() as usize;
    let next_id = next["file_index"].as_u64().unwrap() as usize;
    let total = show["file_count"].as_u64().unwrap() + movie["file_count"].as_u64().unwrap();
    let answers = [
        next["code"].as_str().unwrap().to_owned(),
        next_id.to_string(),
        show["files"][1]["path"]
            .as_str()
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap()
            .to_owned(),
        watched["viewed"][0]["timecode"].to_string(),
        show["files"][next_id - 1]["length"].to_string(),
        next["remaining_unwatched"].to_string(),
        show["files"][watched_id - 1]["mime"]
            .as_str()
            .unwrap()
            .to_owned(),
        play["file_path"].as_str().unwrap().to_owned(),
        playlist["playlist_url"]
            .as_str()
            .unwrap()
            .split_once('?')
            .unwrap()
            .1
            .to_owned(),
        total.to_string(),
    ];
    #[derive(serde::Deserialize)]
    struct Evaluation {
        qa_pair: Vec<Question>,
    }
    #[derive(serde::Deserialize)]
    struct Question {
        question: String,
        answer: String,
    }
    let cases: Evaluation =
        quick_xml::de::from_str(include_str!("../fixtures/mcp-evaluation.xml"))?;
    assert_eq!(cases.qa_pair.len(), answers.len());
    for (case, answer) in cases.qa_pair.iter().zip(answers) {
        assert_eq!(case.answer, answer, "{}", case.question);
    }

    server
        .call("mark_viewed", json!({"hash": tv, "file_index": 3}))
        .await?;
    let done = server.call("get_next_unwatched", json!({})).await?;
    assert_eq!(done["caught_up"], true);
    assert_eq!(done["last_watched"]["code"], "S01E10");
    server.call("unmark_viewed", json!({"hash": tv})).await?;
    let again = server
        .call("get_next_unwatched", json!({"hash": tv}))
        .await?;
    assert_eq!(again["code"], "S01E02");
    server.stop().await
}
