mod bolt;

use std::{collections::BTreeMap, fs::File, io::Read, path::Path};

use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use redb::{ReadableTable, WriteTransaction};
use serde::Deserialize;
use serde_json::{Value, value::RawValue};

use super::{BLOBS, Backend, CONFIG, RECORDS, Store, VIEWED, portable};
use crate::{
    config::{MAX_META, Settings},
    links::hash_id,
    metainfo::{Labels, Metadata, Record, torrent_envelope},
};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Imported {
    pub torrents: usize,
    pub viewed: usize,
    pub settings: bool,
    pub filters: bool,
}

#[derive(Clone, Copy, Debug)]
enum Bucket {
    Settings,
    Viewed,
    Torrents,
}

#[derive(Deserialize)]
struct LegacyFilter {
    version: Option<u32>,
    whitelist: Option<Vec<String>>,
    blacklist: Option<Vec<String>>,
    referers: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct LegacyTorrent {
    #[serde(rename = "DisplayName")]
    name: Option<String>,
    #[serde(rename = "InfoBytes")]
    info: Option<String>,
    #[serde(rename = "Trackers")]
    trackers: Option<Vec<Option<Vec<String>>>>,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    timestamp: u64,
    #[serde(flatten)]
    labels: Labels,
}

impl Store {
    /// Import in a single transaction before starting any network listeners.
    /// Existing settings, torrents and individual positions take precedence.
    pub fn import_torrserver(&self, source: &Path) -> Result<Imported> {
        let Backend::Writable(db) = self.backend.as_ref() else {
            anyhow::bail!("read-only database");
        };
        let tx = db.begin_write()?;
        let mut totals = Imported::default();
        let mut found = false;
        let mut visit = |bucket: Bucket, key: &str, data: &[u8]| {
            import(&tx, &mut totals, bucket, key, data)
                .with_context(|| format!("invalid {bucket:?} entry {key:?}"))
        };
        // TorrServer prefers JSON when both backends contain the same entry.
        if source.is_dir() {
            for (bucket, name) in [
                (Bucket::Settings, "settings.json"),
                (Bucket::Viewed, "viewed.json"),
                (Bucket::Torrents, "torrents.json"),
            ] {
                let path = source.join(name);
                if !path.try_exists()? {
                    continue;
                }
                found = true;
                let mut data = Vec::new();
                let limit = 4 * MAX_META;
                File::open(&path)?
                    .take((limit + 1) as u64)
                    .read_to_end(&mut data)?;
                ensure!(data.len() <= limit, "{} exceeds 32 MiB", path.display());
                let entries: BTreeMap<String, &RawValue> = serde_json::from_slice(&data)
                    .with_context(|| format!("read {}", path.display()))?;
                for (key, value) in entries {
                    visit(bucket, &key, value.get().as_bytes())?;
                }
            }
        }
        let path = if source.is_dir() {
            source.join("config.db")
        } else {
            source.to_owned()
        };
        if path.try_exists()? {
            found = true;
            bolt::read(&path, visit).with_context(|| format!("read {}", path.display()))?;
        }
        ensure!(
            found,
            "no TorrServer database or backup found in {}",
            source.display()
        );
        if totals.viewed != 0 {
            portable::sync_viewed(&tx, &self.json_dir)?;
        }
        tx.commit()?;
        Ok(totals)
    }
}

fn import(
    tx: &WriteTransaction,
    totals: &mut Imported,
    bucket: Bucket,
    key: &str,
    data: &[u8],
) -> Result<()> {
    match bucket {
        Bucket::Settings if key == "BitTorr" => {
            let mut config = tx.open_table(CONFIG)?;
            if config.get("settings")?.is_none() {
                let mut settings: Settings = serde_json::from_slice(data)?;
                // Do not activate services or reuse credentials and filesystem
                // locations intended for another host during a data import.
                let defaults = Settings::default();
                settings.torrents_save_path.clear();
                settings.remove_cache_on_drop = true;
                settings.enable_dlna = false;
                settings.enable_bonjour = false;
                settings.enable_lpd = false;
                settings.lpd_ipv6 = false;
                settings.force_encrypt = false;
                settings.responsive_mode = false;
                settings.smart_start = false;
                settings.enable_debug = false;
                settings.disable_upnp = true;
                settings.trackers_list_url.clear();
                settings.use_tracker_mirrors = false;
                settings.enable_webtorrent = false;
                settings.webtorrent_stun = defaults.webtorrent_stun;
                settings.enable_torznab_search = false;
                settings.enable_rutor_search = false;
                settings.rutor_auto_update = false;
                settings.rutor_url = defaults.rutor_url;
                settings.torznab_urls.clear();
                settings.tmdb_settings = defaults.tmdb_settings;
                settings.extra.clear();
                settings.validate()?;
                config.insert("settings", serde_json::to_vec(&settings)?.as_slice())?;
                totals.settings = true;
            }
        }
        Bucket::Settings if key == "waf" => {
            let mut config = tx.open_table(CONFIG)?;
            if config.get("waf")?.is_none() {
                let rules: LegacyFilter = serde_json::from_slice(data)?;
                ensure!(
                    rules.version.unwrap_or(1) <= 1,
                    "unsupported filter version"
                );
                let lists = serde_json::json!({
                    "whitelist": rules.whitelist.unwrap_or_default().join("\n"),
                    "blacklist": rules.blacklist.unwrap_or_default().join("\n"),
                    "referers": rules.referers.unwrap_or_default().join("\n")
                });
                let bytes = serde_json::to_vec(&lists)?;
                ensure!(bytes.len() <= 256 * 1024, "filter exceeds 256 KiB");
                config.insert("waf", bytes.as_slice())?;
                totals.filters = true;
            }
        }
        Bucket::Settings => {}
        Bucket::Viewed => {
            let hash = hash_id(key)?;
            let positions: BTreeMap<i32, Value> = serde_json::from_slice(data)?;
            let mut table = tx.open_table(VIEWED)?;
            for (index, time) in positions {
                let key = (hash.as_str(), index);
                if table.get(key)?.is_some() {
                    continue;
                }
                let time = match time {
                    Value::Object(map) if map.is_empty() => 0.0,
                    value => value.as_f64().context("invalid timecode")?,
                };
                ensure!(index > 0 && time >= 0.0, "invalid viewed entry");
                table.insert(key, time)?;
                totals.viewed += 1;
            }
        }
        Bucket::Torrents => {
            let hash = hash_id(key)?;
            let mut records = tx.open_table(RECORDS)?;
            if records.get(hash.as_str())?.is_some() {
                return Ok(());
            }
            let old: LegacyTorrent = serde_json::from_slice(data)?;
            let trackers = old
                .trackers
                .into_iter()
                .flatten()
                .flatten()
                .flatten()
                .filter(|s| s.len() <= 2048)
                .take(64)
                .collect();
            let mut record = Record {
                hash: hash.clone(),
                name: old.name.unwrap_or_default(),
                timestamp: old.timestamp,
                torrent_size: old.size,
                labels: old.labels,
                media_kind: None,
                trackers,
                private: false,
                peers: Vec::new(),
            };
            if let Some(info) = old.info.filter(|info| !info.is_empty()) {
                let bytes = STANDARD.decode(info)?;
                let meta = Metadata::parse(torrent_envelope(&bytes, &record.trackers))?;
                ensure!(meta.hash == hash, "info hash mismatch");
                record.media_kind = Some(meta.media_kind());
                record.name = meta.name;
                record.torrent_size = meta.total;
                record.private = meta.private;
                tx.open_table(BLOBS)?
                    .insert(hash.as_str(), meta.bytes.as_ref())?;
            }
            ensure!(record.name.len() <= 2048, "torrent name too long");
            if record.labels.title.is_empty() {
                record.labels.title.clone_from(&record.name);
            }
            record.labels.validate()?;
            records.insert(hash.as_str(), serde_json::to_vec(&record)?.as_slice())?;
            totals.torrents += 1;
        }
    }
    Ok(())
}
