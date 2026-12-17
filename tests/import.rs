use std::{fs, io::Read};

use anyhow::Result;
use crabserver::{
    config::{MIB, Settings},
    metainfo::Metadata,
    store::{Imported, Store},
};
use flate2::read::GzDecoder;
use serde_json::{Value, json};

const HASH: &str = "775a0576efffa5f6bb8b827ef70461662f4c70bb";

// Created with MatriX.152's settings.TorrentDB, metainfo and bbolt v1.4.3.
// One .torrent and 128 magnet links exercise both branch and leaf pages.
fn fixture() -> Result<Vec<u8>> {
    let compressed = include_bytes!("fixtures/torrserver.db.gz");
    let mut bytes = Vec::new();
    GzDecoder::new(compressed.as_slice()).read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[tokio::test]
async fn imports_real_bbolt_and_preserves_existing_entries() -> Result<()> {
    let source = tempfile::tempdir()?;
    let path = source.path().join("config.db");
    let bytes = fixture()?;
    fs::write(&path, &bytes)?;
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path(), false)?;
    let result = store.import_torrserver(source.path())?;
    assert_eq!(
        result,
        Imported {
            torrents: 129,
            viewed: 129,
            settings: true,
            filters: false,
        }
    );
    assert_eq!(store.records()?.len(), 129);
    let mut example = store
        .records()?
        .into_iter()
        .find(|r| r.hash == HASH)
        .unwrap();
    assert_eq!(example.labels.title, "Первый фильм");
    assert_eq!(example.labels.data, r#"{"selected":1}"#);
    assert_eq!(example.trackers, ["http://tracker.example/announce"]);
    let meta = Metadata::parse(store.blob(HASH.into()).await?.unwrap())?;
    assert_eq!(meta.hash, HASH);
    assert_eq!(meta.file(1).unwrap().path, "Example.mp4");
    assert_eq!(store.viewed(Some(HASH))?[0].timecode, 23.25);
    assert_eq!(store.viewed(None)?[0].timecode, 0.0);
    let settings = store.load::<Settings>("settings")?;
    assert_eq!(settings.cache_size, 16 * MIB);
    assert!(settings.track_timecode);
    example.labels.title = "My title".into();
    store.put(&example, None).await?;
    assert_eq!(store.import_torrserver(&path)?, Imported::default());
    assert_eq!(
        store
            .records()?
            .into_iter()
            .find(|r| r.hash == HASH)
            .unwrap()
            .labels
            .title,
        "My title"
    );
    assert_eq!(fs::read(path)?, bytes);
    Ok(())
}

#[test]
fn json_precedence_and_rollback_on_corruption() -> Result<()> {
    let source = tempfile::tempdir()?;
    let path = source.path().join("config.db");
    let mut data = fixture()?;
    data[72] ^= 1;
    data[4096 + 72] ^= 1;
    fs::write(&path, data)?;
    fs::write(
        source.path().join("viewed.json"),
        format!(r#"{{"{HASH}":{{"1":123.5}}}}"#),
    )?;
    fs::write(
        source.path().join("settings.json"),
        r#"{"BitTorr":{"PreloadCache":25}}"#,
    )?;
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path(), false)?;
    assert!(store.import_torrserver(source.path()).is_err());
    assert!(store.viewed(None)?.is_empty());
    assert_eq!(store.load::<Settings>("settings")?, Settings::default());
    fs::write(path, fixture()?)?;
    store.import_torrserver(source.path())?;
    assert_eq!(store.viewed(Some(HASH))?[0].timecode, 123.5);
    assert_eq!(store.load::<Settings>("settings")?.preload_cache, 25);
    assert!(!store.load::<Settings>("settings")?.disable_upload);
    Ok(())
}

#[test]
fn import_preserves_the_upload_choice() -> Result<()> {
    let source = tempfile::tempdir()?;
    for disabled in [false, true] {
        let config = json!({"BitTorr": {"DisableUpload": disabled}});
        fs::write(
            source.path().join("settings.json"),
            serde_json::to_vec(&config)?,
        )?;
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), false)?;
        store.import_torrserver(source.path())?;
        assert_eq!(store.load::<Settings>("settings")?.disable_upload, disabled);
    }
    Ok(())
}

#[test]
fn transfers_network_filters_without_activating_services() -> Result<()> {
    let source = tempfile::tempdir()?;
    let path = source.path().join("settings.json");
    let original = json!({
        "BitTorr": {
            "EnableLPD": true,
            "EnableBonjour": true,
            "EnableDLNA": true,
            "DisableUPNP": false,
            "UseTrackerMirrors": true,
            "EnableWebTorrent": true,
            "WebTorrentSTUN": "internal.local:1234",
            "RutorAutoUpdate": true,
            "RutorURL": "https://rutor.invalid/data",
            "TrackersListURL": "https://example.org/list?key=private",
            "TorznabUrls": [{"Host":"http://indexer.example", "Key":"private"}]
        },
        "waf": {
            "version": 1,
            "whitelist": ["127.0.0.1", "192.168.10.0/24"],
            "blacklist": null,
            "referers": ["blocked.example"]
        }
    });
    fs::write(&path, serde_json::to_vec(&original)?)?;
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path(), false)?;
    assert!(store.import_torrserver(source.path())?.filters);
    let settings = store.load::<Settings>("settings")?;
    assert!(!settings.enable_lpd && !settings.enable_bonjour && !settings.enable_dlna);
    assert!(settings.disable_upnp);
    assert!(settings.trackers_list_url.is_empty());
    assert!(!settings.use_tracker_mirrors);
    assert!(!settings.enable_webtorrent);
    assert!(!settings.rutor_auto_update);
    assert_eq!(settings.rutor_url, Settings::default().rutor_url);
    assert_eq!(
        settings.webtorrent_stun,
        Settings::default().webtorrent_stun
    );
    assert!(settings.torznab_urls.is_empty());
    let filter = store.load::<Value>("waf")?;
    assert_eq!(filter["whitelist"], "127.0.0.1\n192.168.10.0/24");
    assert_eq!(filter["blacklist"], "");
    assert_eq!(filter["referers"], "blocked.example");
    fs::write(path, r#"{"waf":{"version":1,"whitelist":[]}}"#)?;
    store.import_torrserver(source.path())?;
    assert_eq!(store.load::<Value>("waf")?, filter);
    Ok(())
}

#[test]
fn offline_filter_reset_retains_imported_data() -> Result<()> {
    let source = tempfile::tempdir()?;
    let dir = tempfile::tempdir()?;
    fs::write(source.path().join("config.db"), fixture()?)?;
    fs::write(
        source.path().join("settings.json"),
        r#"{"waf":{"version":1,"blacklist":["127.0.0.1"]}}"#,
    )?;
    let run = |arg: &str| {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_crabserver"));
        command.arg("--path").arg(dir.path()).arg(arg);
        command
    };
    let import = run("--import-torrserver").arg(source.path()).output()?;
    assert!(import.status.success());
    assert!(String::from_utf8_lossy(&import.stdout).contains("--reset-waf"));
    let store = Store::open(dir.path(), true)?;
    assert_eq!(store.load::<Value>("waf")?["blacklist"], "127.0.0.1");
    drop(store);

    let result = run("--reset-waf").output()?;
    assert!(result.status.success());
    let store = Store::open(dir.path(), true)?;
    let filter = store.load::<Value>("waf")?;
    assert_eq!(
        filter,
        json!({"whitelist":"", "blacklist":"", "referers":""})
    );
    assert_eq!(store.records()?.len(), 129);
    assert_eq!(store.viewed(Some(HASH))?[0].timecode, 23.25);
    assert!(store.load::<Settings>("settings")?.track_timecode);
    Ok(())
}
