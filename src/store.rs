mod import;
mod portable;

pub use import::Imported;
pub use portable::{Preferences, StorageChange};

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use redb::{
    Database, ReadOnlyDatabase, ReadTransaction, ReadableDatabase, ReadableTable, TableDefinition,
    WriteTransaction,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    config::{MIB, Settings},
    metainfo::{Metadata, Record},
};

const RECORDS: TableDefinition<&str, &[u8]> = TableDefinition::new("library");
const BLOBS: TableDefinition<&str, &[u8]> = TableDefinition::new("metainfo");
const CONFIG: TableDefinition<&str, &[u8]> = TableDefinition::new("config");
const VIEWED: TableDefinition<(&str, i32), f64> = TableDefinition::new("viewed");

const TRACKER_DEFAULTS_V2: &str = "tracker-defaults-v2";
const LEGACY_TRACKERS: &str =
    "udp://tracker.opentrackr.org:1337/announce\nudp://open.stealth.si:80/announce";

// Run after restoring the selected settings file. Mark even new databases so
// users can explicitly choose the old pair later without it being overwritten.
fn upgrade_tracker_defaults(tx: &WriteTransaction, dir: &Path) -> Result<()> {
    let mut config = tx.open_table(CONFIG)?;
    if config.get(TRACKER_DEFAULTS_V2)?.is_some() {
        return Ok(());
    }
    config.insert(TRACKER_DEFAULTS_V2, b"true".as_slice())?;
    let mut settings: Settings = match config.get("settings")? {
        Some(entry) => serde_json::from_slice(entry.value())?,
        None => return Ok(()),
    };
    if settings.default_trackers != LEGACY_TRACKERS {
        return Ok(());
    }
    settings.default_trackers = Settings::default().default_trackers;
    config.insert("settings", serde_json::to_vec(&settings)?.as_slice())?;
    drop(config);
    portable::sync_settings(tx, dir)
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Viewed {
    pub hash: String,
    pub file_index: i32,
    #[serde(default)]
    pub timecode: f64,
}

enum Backend {
    Writable(Database),
    ReadOnly(ReadOnlyDatabase),
}

#[derive(Clone)]
pub struct Store {
    backend: Arc<Backend>,
    json_dir: Arc<PathBuf>,
}

pub struct Snapshot(redb::ReadOnlyTable<&'static str, &'static [u8]>);

impl Snapshot {
    pub fn record(&self, hash: &str) -> Result<Option<Record>> {
        let Some(bytes) = self.0.get(hash)? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_slice(bytes.value())?))
    }
}

impl Store {
    pub fn open(dir: &Path, read_only: bool) -> Result<Self> {
        let path = dir.join("crabserver.redb");
        let json_dir = dir.join("crabserver-json");
        let mut builder = Database::builder();
        let cache_bytes = if crate::ROUTER_LITE {
            256 * 1024
        } else {
            4 * MIB as usize
        };
        builder.set_cache_size(cache_bytes);
        let backend = if read_only {
            Backend::ReadOnly(builder.open_read_only(&path)?)
        } else {
            std::fs::create_dir_all(dir)?;
            let db = builder.create(&path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            }
            let tx = db.begin_write()?;
            tx.open_table(RECORDS)?;
            tx.open_table(BLOBS)?;
            {
                let mut config = tx.open_table(CONFIG)?;
                if config.get("instance")?.is_none() {
                    let id = uuid::Uuid::new_v4().to_string();
                    config.insert("instance", serde_json::to_vec(&id)?.as_slice())?;
                }
            }
            tx.open_table(VIEWED)?;
            portable::restore(&tx, &json_dir)?;
            upgrade_tracker_defaults(&tx, &json_dir)?;
            tx.commit()?;
            Backend::Writable(db)
        };
        Ok(Self {
            backend: Arc::new(backend),
            json_dir: Arc::new(json_dir),
        })
    }

    fn read(&self) -> Result<ReadTransaction> {
        Ok(match self.backend.as_ref() {
            Backend::Writable(db) => db.begin_read()?,
            Backend::ReadOnly(db) => db.begin_read()?,
        })
    }

    /// Keep fsync and the single-writer queue off the Tokio network workers.
    async fn write<F>(&self, change: F) -> Result<()>
    where
        F: FnOnce(&WriteTransaction) -> Result<()> + Send + 'static,
    {
        let db = self.backend.clone();
        tokio::task::spawn_blocking(move || {
            let Backend::Writable(db) = db.as_ref() else {
                bail!("read-only database");
            };
            let tx = db.begin_write()?;
            change(&tx)?;
            tx.commit()?;
            Ok(())
        })
        .await?
    }

    pub fn load<T: DeserializeOwned + Default>(&self, key: &str) -> Result<T> {
        let table = self.read()?.open_table(CONFIG)?;
        match table.get(key)? {
            Some(data) => {
                Ok(serde_json::from_slice(data.value()).context("invalid stored settings")?)
            }
            None => Ok(T::default()),
        }
    }

    pub async fn save<T: Serialize>(&self, key: &'static str, settings: &T) -> Result<()> {
        self.save_config(key, settings, None).await
    }

    pub(crate) async fn save_config<T: Serialize>(
        &self,
        key: &'static str,
        settings: &T,
        json: Option<bool>,
    ) -> Result<()> {
        let data = serde_json::to_vec(settings)?;
        let dir = self.json_dir.clone();
        self.write(move |tx| {
            tx.open_table(CONFIG)?.insert(key, data.as_slice())?;
            if key == "settings" {
                if let Some(json) = json {
                    portable::set_settings_format(tx, json)?;
                }
                portable::sync_settings(tx, &dir)?;
            }
            Ok(())
        })
        .await
    }

    pub fn snapshot(&self) -> Result<Snapshot> {
        Ok(Snapshot(self.read()?.open_table(RECORDS)?))
    }

    pub fn records(&self) -> Result<Vec<Record>> {
        self.load_records(false)
    }

    pub fn summaries(&self) -> Result<Vec<Record>> {
        self.load_records(true)
    }

    fn load_records(&self, compact: bool) -> Result<Vec<Record>> {
        // While building the startup index, upgrade older entries from local
        // metainfo one at a time. A read-only server keeps the result in memory.
        let upgrade = match self.backend.as_ref() {
            Backend::Writable(db) if compact => Some(db.begin_write()?),
            _ => None,
        };
        let read = self.read()?;
        let table = read.open_table(RECORDS)?;
        let blobs = read.open_table(BLOBS)?;
        let mut records = Vec::new();
        for entry in table.iter()? {
            let (key, bytes) = entry?;
            let mut record: Record = serde_json::from_slice(bytes.value())?;
            if compact
                && record.media_kind.is_none()
                && let Some(blob) = blobs.get(key.value())?
                && let Ok(meta) = Metadata::parse(Bytes::copy_from_slice(blob.value()))
                && meta.hash == record.hash
            {
                record.media_kind = Some(meta.media_kind());
                if let Some(tx) = &upgrade {
                    tx.open_table(RECORDS)?
                        .insert(key.value(), serde_json::to_vec(&record)?.as_slice())?;
                }
            }
            if compact {
                record.compact();
            }
            records.push(record);
        }
        if let Some(tx) = upgrade {
            tx.commit()?;
        }
        Ok(records)
    }

    pub async fn blob(&self, hash: String) -> Result<Option<Bytes>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            let table = store.read()?.open_table(BLOBS)?;
            Ok(table
                .get(hash.as_str())?
                .map(|blob| Bytes::copy_from_slice(blob.value())))
        })
        .await?
    }

    pub async fn put(&self, record: &Record, blob: Option<Bytes>) -> Result<()> {
        let hash = record.hash.clone();
        let data = serde_json::to_vec(record)?;
        self.write(move |tx| {
            tx.open_table(RECORDS)?
                .insert(hash.as_str(), data.as_slice())?;
            if let Some(blob) = blob {
                tx.open_table(BLOBS)?.insert(hash.as_str(), blob.as_ref())?;
            }
            Ok(())
        })
        .await
    }

    pub async fn remove(&self, hash: Option<String>) -> Result<()> {
        self.write(move |tx| {
            let mut records = tx.open_table(RECORDS)?;
            let mut blobs = tx.open_table(BLOBS)?;
            if let Some(hash) = hash {
                records.remove(hash.as_str())?;
                blobs.remove(hash.as_str())?;
            } else {
                records.retain(|_, _| false)?;
                blobs.retain(|_, _| false)?;
            }
            Ok(())
        })
        .await
    }

    pub fn viewed(&self, filter: Option<&str>) -> Result<Vec<Viewed>> {
        let table = self.read()?.open_table(VIEWED)?;
        let range = match filter {
            Some(hash) => table.range((hash, i32::MIN)..=(hash, i32::MAX))?,
            None => table.iter()?,
        };
        range
            .map(|item| {
                let (key, time) = item?;
                let (hash, file_index) = key.value();
                Ok(Viewed {
                    hash: hash.into(),
                    file_index,
                    timecode: time.value(),
                })
            })
            .collect()
    }

    pub async fn mark(&self, viewed: Viewed, only_new: bool) -> Result<()> {
        let key = (viewed.hash.as_str(), viewed.file_index);
        if only_new && self.read()?.open_table(VIEWED)?.get(key)?.is_some() {
            return Ok(());
        }
        let dir = self.json_dir.clone();
        self.write(move |tx| {
            let key = (viewed.hash.as_str(), viewed.file_index);
            let mut table = tx.open_table(VIEWED)?;
            if !only_new || table.get(key)?.is_none() {
                table.insert(key, viewed.timecode)?;
                drop(table);
                portable::sync_viewed(tx, &dir)?;
            }
            Ok(())
        })
        .await
    }

    pub async fn forget(&self, hash: String, index: i32) -> Result<()> {
        let dir = self.json_dir.clone();
        self.write(move |tx| {
            let mut table = tx.open_table(VIEWED)?;
            if index == -1 {
                let range = (hash.as_str(), i32::MIN)..=(hash.as_str(), i32::MAX);
                table.retain_in(range, |_, _| false)?;
            } else {
                table.remove((hash.as_str(), index))?;
            }
            drop(table);
            portable::sync_viewed(tx, &dir)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn updates_only_unchanged_tracker_defaults_once_in_each_store() -> Result<()> {
        for json in [false, true] {
            for list in [LEGACY_TRACKERS, "", "https://tracker.example.org/announce"] {
                let dir = tempfile::tempdir()?;
                let db = Store::open(dir.path(), false)?;
                let saved = Settings {
                    default_trackers: list.to_owned(),
                    trackers_list_url: "https://example.org/list".into(),
                    use_tracker_mirrors: false,
                    retrackers_mode: 3,
                    ..Default::default()
                };
                db.save_config("settings", &saved, Some(json)).await?;
                // Simulate a database from before the one-time upgrade.
                db.write(|tx| {
                    tx.open_table(CONFIG)?.remove(TRACKER_DEFAULTS_V2)?;
                    Ok(())
                })
                .await?;
                drop(db);

                let db = Store::open(dir.path(), false)?;
                let mut expected = saved.clone();
                if list == LEGACY_TRACKERS {
                    expected.default_trackers = Settings::default().default_trackers;
                }
                assert_eq!(db.load::<Settings>("settings")?, expected);
                drop(db);

                let db = Store::open(dir.path(), false)?;
                assert_eq!(db.load::<Settings>("settings")?, expected);
                db.save("settings", &saved).await?;
                drop(db);
                let db = Store::open(dir.path(), false)?;
                assert_eq!(db.load::<Settings>("settings")?, saved);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn persists_config_and_preserves_playback_on_seeks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Store::open(dir.path(), false)?;
        let config = Settings {
            track_timecode: true,
            ..Default::default()
        };
        db.save("settings", &config).await?;
        let viewed = Viewed {
            hash: "a".repeat(40),
            file_index: 2,
            timecode: 35.25,
        };
        db.mark(viewed.clone(), false).await?;
        db.mark(
            Viewed {
                timecode: 0.0,
                ..viewed.clone()
            },
            true,
        )
        .await?;
        drop(db);
        let db = Store::open(dir.path(), true)?;
        assert_eq!(db.load::<Settings>("settings")?, config);
        assert_eq!(db.viewed(Some(&viewed.hash))?[0].timecode, 35.25);
        assert!(db.forget(viewed.hash.clone(), -1).await.is_err());
        drop(db);
        let db = Store::open(dir.path(), false)?;
        db.forget(viewed.hash, -1).await?;
        assert!(db.viewed(None)?.is_empty());
        Ok(())
    }
}
