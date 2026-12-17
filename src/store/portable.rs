//! Optional JSON storage for compatibility with TorrServer. While the server
//! runs, redb is the indexed view. Changes to each file are serialized with
//! its redb write transaction and published by atomic rename. A writable
//! restart loads the selected files, including edits made while stopped.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{BufReader, BufWriter, Read, Write},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use redb::{ReadableTable, WriteTransaction};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{Error, MapAccess, Visitor},
};
use tempfile::NamedTempFile;

use super::{CONFIG, Store, VIEWED};
use crate::{
    config::{MIB, Settings},
    links::hash_id,
};

const SETTINGS: &str = "settings.json";
const VIEWED_FILE: &str = "viewed.json";
const MAX_FILE: u64 = 32 * MIB;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    #[default]
    #[serde(alias = "bbolt")]
    Redb,
    Json,
}

#[derive(Default, Deserialize, Serialize)]
pub struct Preferences {
    settings: Format,
    viewed: Format,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageChange {
    settings: Option<Format>,
    viewed: Option<Format>,
}

impl StorageChange {
    pub fn empty(&self) -> bool {
        self.settings.is_none() && self.viewed.is_none()
    }
}

#[derive(Deserialize, Serialize)]
struct SettingsFile {
    #[serde(rename = "BitTorr")]
    settings: Settings,
}

fn preferences(tx: &WriteTransaction) -> Result<Preferences> {
    let table = tx.open_table(CONFIG)?;
    if let Some(value) = table.get("storage")? {
        return Ok(serde_json::from_slice(value.value())?);
    }
    Ok(Preferences::default())
}

impl Store {
    pub async fn change_storage(&self, change: StorageChange) -> Result<()> {
        ensure!(!change.empty(), "no storage preferences provided");
        let dir = self.json_dir.clone();
        self.write(move |tx| {
            let mut selected = preferences(tx)?;
            if let Some(settings) = change.settings
                && settings != selected.settings
            {
                if settings == Format::Json {
                    write_settings(tx, &dir)?;
                }
                selected.settings = settings;
            }
            if let Some(viewed) = change.viewed
                && viewed != selected.viewed
            {
                if viewed == Format::Json {
                    write_viewed(tx, &dir)?;
                }
                selected.viewed = viewed;
            }
            let bytes = serde_json::to_vec(&selected)?;
            tx.open_table(CONFIG)?.insert("storage", bytes.as_slice())?;
            Ok(())
        })
        .await
    }
}

pub(super) fn sync_settings(tx: &WriteTransaction, dir: &Path) -> Result<()> {
    if preferences(tx)?.settings == Format::Json {
        write_settings(tx, dir)?;
    }
    Ok(())
}

pub(super) fn set_settings_format(tx: &WriteTransaction, json: bool) -> Result<()> {
    let mut selected = preferences(tx)?;
    selected.settings = if json { Format::Json } else { Format::Redb };
    let bytes = serde_json::to_vec(&selected)?;
    tx.open_table(CONFIG)?.insert("storage", bytes.as_slice())?;
    Ok(())
}

pub(super) fn sync_viewed(tx: &WriteTransaction, dir: &Path) -> Result<()> {
    if preferences(tx)?.viewed == Format::Json {
        write_viewed(tx, dir)?;
    }
    Ok(())
}

fn write_file(
    dir: &Path,
    name: &str,
    write: impl FnOnce(&mut dyn Write) -> Result<()>,
) -> Result<()> {
    fs::create_dir_all(dir)?;
    ensure!(
        dir.symlink_metadata()?.is_dir(),
        "expected JSON directory, not a symlink"
    );
    let mut file = NamedTempFile::new_in(dir)?;
    {
        let mut writer = BufWriter::new(file.as_file_mut());
        write(&mut writer)?;
        writeln!(writer)?;
        writer.flush()?;
    }
    ensure!(
        file.as_file().metadata()?.len() <= MAX_FILE,
        "JSON exceeds 32 MiB"
    );
    file.as_file().sync_all()?;
    file.persist(dir.join(name))?;
    Ok(())
}

fn write_settings(tx: &WriteTransaction, dir: &Path) -> Result<()> {
    let table = tx.open_table(CONFIG)?;
    let settings = match table.get("settings")? {
        Some(value) => serde_json::from_slice(value.value())?,
        None => Settings::default(),
    };
    write_file(dir, SETTINGS, |out| {
        serde_json::to_writer_pretty(out, &SettingsFile { settings })?;
        Ok(())
    })
}

fn write_viewed(tx: &WriteTransaction, dir: &Path) -> Result<()> {
    // Redb orders tuple keys by hash then file index. Emit each position
    // directly instead of retaining a second in-memory copy of the history.
    write_file(dir, VIEWED_FILE, |out| {
        let mut group = String::new();
        out.write_all(b"{")?;
        for entry in tx.open_table(VIEWED)?.iter()? {
            let (key, time) = entry?;
            let (hash, index) = key.value();
            if group == hash {
                out.write_all(b",")?;
            } else {
                if !group.is_empty() {
                    out.write_all(b"},")?;
                }
                group.clear();
                group.push_str(hash);
                serde_json::to_writer(&mut *out, hash)?;
                out.write_all(b":{")?;
            }
            write!(out, "\"{index}\":")?;
            serde_json::to_writer(&mut *out, &time.value())?;
        }
        if !group.is_empty() {
            out.write_all(b"}")?;
        }
        out.write_all(b"}")?;
        Ok(())
    })
}

fn reader(dir: &Path, name: &str) -> Result<impl Read> {
    let path = dir.join(name);
    let meta = path
        .symlink_metadata()
        .with_context(|| format!("stat {}", path.display()))?;
    ensure!(
        dir.symlink_metadata()?.is_dir() && meta.is_file() && meta.len() <= MAX_FILE,
        "invalid JSON file {}",
        path.display()
    );
    Ok(BufReader::new(File::open(path)?.take(MAX_FILE + 1)))
}

pub(super) fn restore(tx: &WriteTransaction, dir: &Path) -> Result<()> {
    let selection = preferences(tx)?;
    if selection.settings == Format::Json {
        let mut file: SettingsFile = serde_json::from_reader(reader(dir, SETTINGS)?)?;
        file.settings.validate()?;
        let data = serde_json::to_vec(&file.settings)?;
        tx.open_table(CONFIG)?.insert("settings", data.as_slice())?;
    }
    if selection.viewed == Format::Json {
        let mut de = serde_json::Deserializer::from_reader(reader(dir, VIEWED_FILE)?);
        de.deserialize_map(History(tx))?;
        de.end()?;
    }
    Ok(())
}

struct History<'a>(&'a WriteTransaction);

impl<'de> Visitor<'de> for History<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("viewing positions grouped by info hash")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut table = self.0.open_table(VIEWED).map_err(A::Error::custom)?;
        table.retain(|_, _| false).map_err(A::Error::custom)?;
        while let Some((hash, positions)) = map.next_entry::<String, BTreeMap<i32, f64>>()? {
            let hash = hash_id(&hash).map_err(A::Error::custom)?;
            for (index, time) in positions {
                if index < 1 || time < 0.0 {
                    return Err(A::Error::custom("invalid viewing position"));
                }
                table
                    .insert((hash.as_str(), index), time)
                    .map_err(A::Error::custom)?;
            }
        }
        Ok(())
    }
}
