mod preload;
mod status;
pub(crate) mod tree;

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use parking_lot::{Mutex, RwLock};
use tokio::sync::{Mutex as AsyncMutex, Notify, watch};
use tokio_util::sync::CancellationToken;

use crate::{
    config::{Args, MAX_TRACKERS, MIB, Settings},
    engine::{Engine, Live},
    links::{Source, pack},
    metainfo::{Labels, Metadata, Record},
    store::{Snapshot, Store},
};

use preload::Preload;
pub use status::Status;

const MAX_ACTIVE_TORRENTS: usize = if crate::ROUTER_LITE { 2 } else { 64 };
const MAX_ACTIVE_META: usize = if crate::ROUTER_LITE { 2 } else { 64 } * MIB as usize;
pub(crate) const ACTIVE_LIMIT: &str = "too many active torrents";
pub(crate) const METADATA_LIMIT: &str = "active metainfo budget exhausted";

#[derive(Debug)]
pub(crate) struct CapacityError(&'static str);

impl std::fmt::Display for CapacityError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for CapacityError {}

struct Entry {
    record: Record,
    inferred_category: Option<&'static str>,
    saved: bool,
    token: OnceLock<Option<Arc<str>>>,
    active: Option<Arc<Active>>,
}

impl Entry {
    fn new(mut record: Record, saved: bool, active: Option<Arc<Active>>) -> Self {
        if saved && active.is_none() {
            record.compact();
        }
        // Resolve once per edit, not on every status poll. Keep the original
        // labels for edits, shared links and later magnet metadata.
        let inferred_category = record
            .labels
            .category_auto()
            .then(|| record.inferred_category());
        Self {
            record,
            inferred_category,
            saved,
            token: OnceLock::new(),
            active,
        }
    }

    fn category(&self) -> &str {
        let category = self.record.labels.category.as_str();
        if category == "uncategorized" {
            return "";
        }
        self.inferred_category.unwrap_or(category)
    }

    fn deactivate(&mut self) -> Option<Arc<Active>> {
        let active = self.active.take()?;
        self.record.compact();
        self.token.take();
        Some(active)
    }

    fn full_record(&self, store: &Store) -> Result<Record> {
        if self.saved && self.active.is_none() {
            return store
                .snapshot()?
                .record(&self.record.hash)?
                .context("missing saved record");
        }
        Ok(self.record.clone())
    }

    fn token(&self) -> Option<Arc<str>> {
        self.active.as_ref()?;
        self.token
            .get_or_init(|| pack(&self.record).ok().map(Arc::from))
            .clone()
    }
}

pub struct Active {
    pub hash: String,
    metadata: OnceLock<Result<Arc<Metadata>, String>>,
    metadata_leases: Arc<()>,
    metadata_from_peers: bool,
    ready: Notify,
    touched: Mutex<Instant>,
    live: RwLock<Option<Arc<Live>>>,
    cancel: CancellationToken,
    preload: Mutex<Preload>,
}

/// A detached resolver can be dropped before it publishes its result. Wake
/// waiting players and allow another add to retry, even after a worker panic.
struct PendingResolution<'a>(&'a Active);

impl Drop for PendingResolution<'_> {
    fn drop(&mut self) {
        let active = self.0;
        if !active.cancel.is_cancelled() && active.metadata.get().is_none() {
            active.publish_metadata(Err("metadata lookup interrupted".into()));
        }
    }
}

impl Active {
    fn new(hash: String, meta: Option<Metadata>) -> Self {
        // Only a missing local .torrent goes through the magnet resolver.
        let metadata_from_peers = meta.is_none();
        let metadata = OnceLock::new();
        if let Some(data) = meta {
            let _ = metadata.set(Ok(Arc::new(data)));
        }
        Self {
            hash,
            metadata,
            metadata_leases: Arc::new(()),
            metadata_from_peers,
            ready: Notify::new(),
            touched: Mutex::new(Instant::now()),
            live: RwLock::new(None),
            cancel: CancellationToken::new(),
            preload: Mutex::default(),
        }
    }

    pub fn touch(&self) {
        *self.touched.lock() = Instant::now();
    }

    /// Keep the file list through idle cleanup without pinning a cache, peers
    /// or the torrent itself after an explicit drop.
    pub(crate) fn retain_metadata(&self) -> Arc<()> {
        self.metadata_leases.clone()
    }

    fn metadata_in_use(&self) -> bool {
        Arc::strong_count(&self.metadata_leases) > 1
    }

    fn metadata_bytes(&self) -> usize {
        match self.metadata.get() {
            Some(Ok(meta)) => meta.memory_bytes(),
            _ => 0,
        }
    }

    pub(crate) fn has_file(&self, index: usize) -> bool {
        self.metadata.get().is_some_and(|result| {
            result
                .as_ref()
                .is_ok_and(|metadata| metadata.file(index).is_some())
        })
    }

    fn publish_metadata(&self, result: Result<Arc<Metadata>, String>) {
        let _ = self.metadata.set(result);
        self.touch();
        self.ready.notify_waiters();
    }

    pub async fn metadata(&self) -> Result<Arc<Metadata>> {
        let ready = self.ready.notified();
        if self.metadata.get().is_none() {
            tokio::select! {
                _ = self.cancel.cancelled() => bail!("torrent closed"),
                _ = ready => {}
            }
        }
        ensure!(!self.cancel.is_cancelled(), "torrent closed");
        self.metadata
            .get()
            .context("missing metadata")?
            .clone()
            .map_err(anyhow::Error::msg)
    }

    pub fn live(&self) -> Option<Arc<Live>> {
        self.live.read().clone()
    }

    fn idle(&self) -> bool {
        let parked = self.preload.lock().parked.len();
        self.live
            .read()
            .as_ref()
            .is_none_or(|live| Arc::strong_count(live) == 1 + parked)
    }

    fn take_live(&self) -> Option<Arc<Live>> {
        self.stop_preload();
        self.live.write().take()
    }

    async fn close(&self) {
        self.cancel.cancel();
        if let Some(live) = self.take_live() {
            live.close().await;
        }
    }
}

pub struct Library {
    pub args: Arc<Args>,
    pub store: Store,
    pub engine: Engine,
    entries: RwLock<HashMap<String, Entry>>,
    // Mutations commit to the DB in the same order as they are published.
    // No HTTP body, metadata lookup or peer read holds this lock.
    edits: Arc<AsyncMutex<()>>,
    settings: watch::Sender<Arc<Settings>>,
    pub instance: uuid::Uuid,
    revision: std::sync::atomic::AtomicU32,
    enabled: std::sync::atomic::AtomicBool,
    pub(crate) mounted: std::sync::atomic::AtomicBool,
}

impl Library {
    pub fn open(mut args: Args) -> Result<Arc<Self>> {
        args.apply_router_limits();
        args.validate_media()?;
        let args = Arc::new(args);
        let store = Store::open(&args.path, args.rdb)?;
        let instance = store
            .load::<String>("instance")?
            .parse()
            .unwrap_or_else(|_| uuid::Uuid::new_v4());
        let mut settings: Settings = store.load("settings")?;
        settings.validate()?;
        settings.apply_host_limits(&args);
        let entries = store
            .summaries()?
            .into_iter()
            .map(|record| (record.hash.clone(), Entry::new(record, true, None)))
            .collect();
        Ok(Arc::new(Self {
            engine: Engine::new(args.clone()),
            args,
            store,
            entries: RwLock::new(entries),
            edits: Arc::new(AsyncMutex::new(())),
            settings: watch::channel(Arc::new(settings)).0,
            instance,
            revision: std::sync::atomic::AtomicU32::new(1),
            enabled: std::sync::atomic::AtomicBool::new(true),
            mounted: std::sync::atomic::AtomicBool::new(false),
        }))
    }

    pub fn settings(&self) -> Arc<Settings> {
        self.settings.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<Arc<Settings>> {
        self.settings.subscribe()
    }

    pub fn revision(&self) -> u32 {
        self.revision.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(std::sync::atomic::Ordering::Acquire)
    }

    pub async fn set_enabled(&self, enabled: bool) {
        let _edit = self.edits.lock().await;
        self.enabled
            .store(enabled, std::sync::atomic::Ordering::Release);
        if !enabled {
            self.detach(None, true).await;
            self.engine.stop().await;
        }
        self.changed();
    }

    fn changed(&self) {
        self.revision
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn list(&self) -> Vec<Status> {
        let mut items: Vec<_> = self.entries.read().values().map(Entry::status).collect();
        items.sort_by(|a, b| {
            b.timestamp
                .cmp(&a.timestamp)
                .then_with(|| b.labels.title.cmp(&a.labels.title))
                .then_with(|| a.hash.cmp(&b.hash))
        });
        items
    }

    pub fn contains(&self, hash: &str) -> bool {
        self.entries.read().contains_key(hash)
    }

    pub fn record(&self, hash: &str) -> Result<Option<Record>> {
        self.entries
            .read()
            .get(hash)
            .map(|entry| entry.full_record(&self.store))
            .transpose()
    }

    pub async fn snapshot(&self) -> Result<(Vec<Status>, Snapshot)> {
        let _edit = self.edits.lock().await;
        Ok((self.list(), self.store.snapshot()?))
    }

    pub fn timestamp(&self, hash: &str) -> Option<u64> {
        self.entries
            .read()
            .get(hash)
            .map(|entry| entry.record.timestamp)
    }

    pub fn status(&self, hash: &str) -> Option<Status> {
        self.entries.read().get(hash).map(Entry::status)
    }

    pub fn active(&self, hash: &str) -> Option<Arc<Active>> {
        self.entries.read().get(hash)?.active.clone()
    }

    pub fn cache_bytes(&self) -> u64 {
        self.entries
            .read()
            .values()
            .filter_map(|entry| entry.active.as_ref()?.live())
            .map(|live| live.cache.filled())
            .sum()
    }

    pub async fn acquire(self: &Arc<Self>, hash: &str) -> Result<Arc<Active>> {
        ensure!(self.is_enabled(), "server is disabled");
        if let Some(active) = self.active(hash)
            && !active.cancel.is_cancelled()
        {
            active.touch();
            return Ok(active);
        }
        let source = Source {
            hash: hash.into(),
            ..Default::default()
        };
        self.activate(source, Labels::default(), false, true).await
    }

    pub async fn add(
        self: &Arc<Self>,
        source: Source,
        labels: Labels,
        save: bool,
    ) -> Result<Arc<Active>> {
        self.activate(source, labels, save, false).await
    }

    /// Index the watched folder without keeping all its torrents active
    /// or contacting peers until someone opens a file.
    pub async fn import_file(&self, meta: Metadata) -> Result<()> {
        ensure!(!self.args.rdb, "read-only database");
        let _edit = self.edits.lock().await;
        if self.contains(&meta.hash) {
            return Ok(());
        }
        let mut record = Record::new(meta.hash.clone());
        fill_record(&mut record, &meta);
        self.store.put(&record, Some(meta.bytes)).await?;
        self.entries
            .write()
            .insert(record.hash.clone(), Entry::new(record, true, None));
        self.changed();
        Ok(())
    }

    async fn activate(
        self: &Arc<Self>,
        source: Source,
        labels: Labels,
        save: bool,
        existing_only: bool,
    ) -> Result<Arc<Active>> {
        // GET /stream can persist a magnet. Once a mutation starts, finish
        // publishing the record even when a player cancels its request.
        let edit = self.edits.clone().lock_owned().await;
        let library = self.clone();
        tokio::spawn(async move {
            let _edit = edit;
            library
                .activate_locked(source, labels, save, existing_only)
                .await
        })
        .await?
    }

    async fn activate_locked(
        self: &Arc<Self>,
        mut source: Source,
        mut labels: Labels,
        save: bool,
        existing_only: bool,
    ) -> Result<Arc<Active>> {
        ensure!(self.is_enabled(), "server is disabled");
        let hash = source.hash.clone();
        let previous = match self.entries.read().get(&hash) {
            Some(e) => Some((e.full_record(&self.store)?, e.saved, e.active.clone())),
            None => None,
        };
        ensure!(previous.is_some() || !existing_only, "torrent not found");
        ensure!(
            !self.args.rdb || (previous.is_some() && !save),
            "read-only database"
        );
        let (mut record, saved, mut active) = previous.unwrap_or_else(|| {
            let record = Record {
                name: source.name.clone(),
                peers: source.peers.clone(),
                ..Record::new(hash.clone())
            };
            (record, false, None)
        });
        if !existing_only {
            labels.fallback(&source.labels);
            labels.validate()?;
            record.labels.fallback(&labels);
        }
        if record.labels.title.is_empty() {
            record.labels.title = source
                .name
                .replace("rutor.info", "")
                .replace('_', " ")
                .trim()
                .to_owned();
        }
        if let Some(current) = &active
            && (current.cancel.is_cancelled()
                || matches!(current.metadata.get(), Some(Err(_)))
                || (current.metadata.get().is_none() && source.metadata.is_some()))
        {
            current.close().await;
            active = None;
        }
        if !record.private && !source.trackers.is_empty() {
            if record.trackers.is_empty() {
                record.trackers = source.trackers;
            } else if active.is_none() && record.torrent_size == 0 {
                // A retry can supply a working tracker for the same info hash.
                // Prefer the new magnet and keep earlier addresses as fallbacks.
                let mut seen = HashSet::new();
                record.trackers = source
                    .trackers
                    .iter()
                    .chain(&record.trackers)
                    .filter(|url| seen.insert(url.as_str()))
                    .take(MAX_TRACKERS)
                    .cloned()
                    .collect();
            }
        }
        let mut resolve = false;
        let mut new_meta = false;
        let active = if let Some(active) = active {
            active
        } else {
            if saved
                && source.metadata.is_none()
                && let Some(bytes) = self.store.blob(hash.clone()).await?
            {
                source.metadata = Some(Metadata::parse(bytes)?);
            }
            if let Some(meta) = &source.metadata {
                ensure!(meta.hash == hash, "stored torrent hash mismatch");
                fill_record(&mut record, meta);
                new_meta = true;
            } else {
                resolve = true;
            }
            self.reserve_capacity(&hash, source.metadata.as_ref())
                .await?;
            Arc::new(Active::new(hash.clone(), source.metadata))
        };
        if (save && !saved) || (saved && !existing_only && !self.args.rdb) {
            let blob = active
                .metadata
                .get()
                .and_then(|item| item.as_ref().ok())
                .filter(|_| new_meta || !saved)
                .map(|meta| meta.bytes.clone());
            self.store.put(&record, blob).await?;
        }
        active.touch();
        self.entries.write().insert(
            hash,
            Entry::new(record.clone(), saved || save, Some(active.clone())),
        );
        if !existing_only {
            self.changed();
        }
        if resolve {
            let library = self.clone();
            let pending = active.clone();
            tokio::spawn(async move {
                library.resolve(pending, record).await;
            });
        }
        Ok(active)
    }

    /// Called under the edit lock. Only saved torrents can be reopened after
    /// deactivation. A scan must not discard temporary entries or interrupt readers.
    async fn reserve_capacity(&self, hash: &str, addition: Option<&Metadata>) -> Result<()> {
        let mut total = addition.map_or(0, Metadata::memory_bytes);
        let mut count = 0;
        for entry in self.entries.read().values() {
            if let Some(active) = &entry.active
                && active.hash != hash
            {
                count += 1;
                total += active.metadata_bytes();
            }
        }
        if count < MAX_ACTIVE_TORRENTS && total <= MAX_ACTIVE_META {
            return Ok(());
        }

        let closing = {
            let mut items = self.entries.write();
            let mut idle = Vec::new();
            for entry in items.values_mut() {
                if entry.saved
                    && let Some(active) = &entry.active
                    && active.hash != hash
                    && Arc::strong_count(active) == 1
                    && active.idle()
                    && !active.metadata_in_use()
                {
                    let touched = *active.touched.lock();
                    idle.push((touched, active.metadata_bytes(), entry));
                }
            }
            idle.sort_unstable_by_key(|(touched, _, _)| *touched);

            // Plan the entire eviction before changing anything. A request
            // that cannot fit even then must leave the current entries alone.
            let mut needed = 0;
            for (_, bytes, _) in &idle {
                count -= 1;
                total -= bytes;
                needed += 1;
                if count < MAX_ACTIVE_TORRENTS && total <= MAX_ACTIVE_META {
                    break;
                }
            }
            ensure!(count < MAX_ACTIVE_TORRENTS, CapacityError(ACTIVE_LIMIT));
            ensure!(total <= MAX_ACTIVE_META, CapacityError(METADATA_LIMIT));
            idle.into_iter()
                .take(needed)
                .filter_map(|(_, _, entry)| entry.deactivate())
                .collect::<Vec<_>>()
        };
        self.changed();
        for active in closing {
            active.close().await;
        }
        Ok(())
    }

    async fn resolve(&self, active: Arc<Active>, record: Record) {
        let _pending = PendingResolution(&active);
        let settings = self.settings();
        let timeout = settings.metadata_timeout();
        let result = tokio::select! {
            _ = active.cancel.cancelled() => return,
            result = tokio::time::timeout(timeout, self.engine.resolve(&record, &settings)) => {
                result.context("torrent connection timeout").and_then(|inner| inner)
            }
        };
        let _edit = self.edits.lock().await;
        if active.cancel.is_cancelled() {
            return;
        }
        let result = match result {
            Ok(meta) => self.finish_resolution(&active, meta).await,
            Err(error) => Err(error),
        };
        if let Err(error) = &result {
            tracing::warn!(hash=%record.hash, %error, "metadata unavailable");
        }
        active.publish_metadata(result.map_err(|error| error.to_string()));
    }

    async fn finish_resolution(
        &self,
        active: &Arc<Active>,
        meta: Metadata,
    ) -> Result<Arc<Metadata>> {
        self.reserve_capacity(&active.hash, Some(&meta)).await?;
        let (mut record, saved) = {
            let entries = self.entries.read();
            let entry = entries.get(&active.hash).context("torrent removed")?;
            (entry.record.clone(), entry.saved)
        };
        fill_record(&mut record, &meta);
        if saved && !self.args.rdb {
            self.store.put(&record, Some(meta.bytes.clone())).await?;
        }
        self.entries.write().insert(
            active.hash.clone(),
            Entry::new(record, saved, Some(active.clone())),
        );
        self.changed();
        Ok(Arc::new(meta))
    }

    pub async fn start(self: &Arc<Self>, active: &Arc<Active>) -> Result<Arc<Live>> {
        let meta = active.metadata().await?;
        let edit = self.edits.clone().lock_owned().await;
        ensure!(!active.cancel.is_cancelled(), "torrent closed");
        if let Some(live) = active.live() {
            return Ok(live);
        }
        // Cancelling session.add_torrent halfway could leave a torrent in
        // the engine with no Live handle to reclaim its piece cache.
        let library = self.clone();
        let active = active.clone();
        tokio::spawn(async move {
            let _edit = edit;
            library.start_locked(&active, &meta).await
        })
        .await?
    }

    async fn start_locked(&self, active: &Active, meta: &Metadata) -> Result<Arc<Live>> {
        ensure!(self.is_enabled(), "server is disabled");
        let settings = self.settings();
        let record = self.record(&active.hash)?.context("torrent removed")?;
        if !settings.use_disk {
            let needed = settings.capacity(&self.args).min(meta.total);
            let budget = u64::from(self.args.memory_mib) * MIB;
            let mut idle: Vec<_> = self
                .entries
                .read()
                .values()
                .filter_map(|entry| entry.active.as_ref())
                .filter(|other| {
                    other.hash != active.hash && other.idle() && other.live.read().is_some()
                })
                .map(|other| (*other.touched.lock(), other.clone()))
                .collect();
            idle.sort_by_key(|(time, _)| *time);
            for (_, other) in idle {
                if self.engine.reserved_bytes() + needed <= budget {
                    break;
                }
                if let Some(live) = other.take_live() {
                    live.close().await;
                }
            }
        }
        let live = self
            .engine
            .start(meta, &record, &settings, active.cancel.child_token())
            .await?;
        *active.live.write() = Some(live.clone());
        Ok(live)
    }

    pub async fn set(&self, hash: &str, labels: Labels) -> Result<()> {
        self.set_labels(hash, labels, false).await
    }

    pub(crate) async fn set_labels(
        &self,
        hash: &str,
        labels: Labels,
        keep_category: bool,
    ) -> Result<()> {
        ensure!(!self.args.rdb, "read-only database");
        labels.validate()?;
        let _edit = self.edits.lock().await;
        let (mut record, saved, active) = {
            let entries = self.entries.read();
            let entry = entries.get(hash).context("torrent not found")?;
            (
                entry.full_record(&self.store)?,
                entry.saved,
                entry.active.clone(),
            )
        };
        let mut next = labels;
        if next.title.is_empty() {
            next.title.clone_from(&record.name);
        }
        if keep_category {
            next.category = record.labels.category;
        }
        if next.data.is_empty() {
            next.data = record.labels.data;
        }
        record.labels = next;
        if saved {
            self.store.put(&record, None).await?;
        }
        self.entries
            .write()
            .insert(hash.into(), Entry::new(record, saved, active));
        self.changed();
        Ok(())
    }

    /// Closing the last HLS session must not interrupt a direct viewer.
    pub async fn release_idle(&self, closing: &Arc<Active>) {
        // A cancelled codec or its loopback connection can hold a final
        // reader briefly. Give the tasks a bounded chance to unwind. Never
        // hold the edit lock across a delay or close a reopened torrent.
        for delay in [0, 1, 2, 4, 8, 16, 32, 64, 128] {
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            let _edit = self.edits.lock().await;
            if closing.cancel.is_cancelled() {
                return;
            }
            // Only our reference and the library entry may remain.
            if closing.idle() && Arc::strong_count(closing) == 2 {
                if closing.metadata_in_use() {
                    if let Some(live) = closing.take_live() {
                        live.close().await;
                    }
                } else {
                    self.detach(Some(&closing.hash), true).await;
                }
                self.changed();
                return;
            }
        }
    }

    pub async fn remove(&self, hash: Option<&str>, keep_saved: bool) -> Result<()> {
        self.remove_at_revision(hash, keep_saved, None).await
    }

    /// Check destructive confirmations under the same lock as the edit.
    pub(crate) async fn remove_at_revision(
        &self,
        hash: Option<&str>,
        keep_saved: bool,
        expected: Option<u32>,
    ) -> Result<()> {
        let _edit = self.edits.lock().await;
        ensure!(
            expected.is_none_or(|revision| self.revision() == revision),
            "library changed since confirmation"
        );
        if !keep_saved {
            ensure!(!self.args.rdb, "read-only database");
            self.store.remove(hash.map(str::to_owned)).await?;
        }
        self.detach(hash, keep_saved).await;
        if !keep_saved {
            self.engine.forget_peers(hash);
        }
        self.changed();
        Ok(())
    }

    async fn detach(&self, hash: Option<&str>, keep_saved: bool) {
        let mut closing = Vec::new();
        self.entries.write().retain(|id, entry| {
            if hash.is_some_and(|target| target != id) {
                return true;
            }
            if let Some(active) = entry.deactivate() {
                closing.push(active);
            }
            keep_saved && entry.saved
        });
        for active in closing {
            active.close().await;
        }
    }

    pub async fn update_settings(&self, patch: Option<serde_json::Value>) -> Result<()> {
        ensure!(!self.args.rdb, "read-only database");
        let _edit = self.edits.lock().await;
        let old = self.settings();
        // The native Apple clients send the storage selection together with
        // their cache policy. Commit both under the same settings lock.
        let json = self
            .args
            .embedded
            .and_then(|_| patch.as_ref()?.get("StoreSettingsInJson")?.as_bool());
        let mut next = match patch {
            Some(patch) => old.update(patch)?,
            None => Settings::default(),
        };
        next.apply_host_limits(&self.args);
        if next == *old && json.is_none() {
            return Ok(());
        }
        self.store.save_config("settings", &next, json).await?;
        let restart = old.disable_dht != next.disable_dht
            || old.disable_tcp != next.disable_tcp
            || old.disable_utp != next.disable_utp
            || old.enable_ipv6 != next.enable_ipv6
            || old.disable_upnp != next.disable_upnp
            || old.enable_lpd != next.enable_lpd
            || old.lpd_ipv6 != next.lpd_ipv6
            || old.force_encrypt != next.force_encrypt
            || old.enable_webtorrent != next.enable_webtorrent
            || old.webtorrent_stun != next.webtorrent_stun
            || old.disable_upload != next.disable_upload
            || old.upload_rate_limit != next.upload_rate_limit
            || old.peers_listen_port != next.peers_listen_port
            || old.connections_limit != next.connections_limit
            || old.download_rate_limit != next.download_rate_limit;
        let reset_discovery = restart
            || old.disable_pex != next.disable_pex
            || old.torrent_disconnect_timeout != next.torrent_disconnect_timeout
            || old.default_trackers != next.default_trackers
            || old.trackers_list_url != next.trackers_list_url
            || old.use_tracker_mirrors != next.use_tracker_mirrors
            || old.retrackers_mode != next.retrackers_mode;
        let reset_cache = reset_discovery
            || old.cache_size != next.cache_size
            || old.use_disk != next.use_disk
            || old.remove_cache_on_drop != next.remove_cache_on_drop
            || old.torrents_save_path != next.torrents_save_path
            || old.reader_read_a_head != next.reader_read_a_head
            || old.responsive_mode != next.responsive_mode;
        let reset_preload = old.preload_cache != next.preload_cache
            || old.adaptive_preload != next.adaptive_preload
            || old.smart_start != next.smart_start;
        self.settings.send_replace(Arc::new(next));
        if reset_cache {
            let lives: Vec<_> = self
                .entries
                .read()
                .values()
                .filter_map(|entry| {
                    let active = entry.active.as_ref()?;
                    if reset_discovery && !matches!(active.metadata.get(), Some(Ok(_))) {
                        // A client can reopen a failed magnet with just "get".
                        // Retry lazily with the new sources, never on every poll.
                        active.cancel.cancel();
                    }
                    active.take_live()
                })
                .collect();
            for live in lives {
                live.close().await;
            }
        } else if reset_preload {
            for entry in self.entries.read().values() {
                if let Some(active) = &entry.active {
                    active.stop_preload();
                }
            }
        }
        if restart {
            self.engine.stop().await;
        } else if reset_discovery {
            self.engine.forget_peers(None);
        }
        Ok(())
    }

    #[cfg(feature = "desktop-updates")]
    pub(crate) fn playback_active(&self) -> bool {
        self.entries.read().values().any(|entry| {
            entry
                .active
                .as_ref()
                .is_some_and(|active| Arc::strong_count(active) > 1 || !active.idle())
        })
    }

    pub async fn expire(&self) {
        let _edit = self.edits.lock().await;
        self.engine.expire_peers();
        let timeout = self.settings().timeout();
        let mut closing = Vec::new();
        let mut disconnected = Vec::new();
        self.entries.write().retain(|_, entry| {
            if let Some(active) = entry.active.as_ref() {
                if Arc::strong_count(active) > 1 || !active.idle() {
                    active.touch();
                } else if active.touched.lock().elapsed() >= timeout {
                    if active.metadata_in_use() {
                        disconnected.extend(active.take_live());
                        return true;
                    }
                    closing.extend(entry.deactivate());
                    return entry.saved;
                }
            }
            true
        });
        if !closing.is_empty() || !disconnected.is_empty() {
            self.changed();
            for live in disconnected {
                live.close().await;
            }
            for active in closing {
                active.close().await;
            }
        }
    }

    pub async fn shutdown(&self) {
        let _edit = self.edits.lock().await;
        self.detach(None, true).await;
        self.engine.stop().await;
    }
}

fn fill_record(record: &mut Record, metadata: &Metadata) {
    record.name.clone_from(&metadata.name);
    record.torrent_size = metadata.total;
    record
        .media_kind
        .get_or_insert_with(|| metadata.media_kind());
    record.private = metadata.private;
    if record.trackers.is_empty() || metadata.private {
        record.trackers.clone_from(&metadata.trackers);
    }
    if record.labels.title.is_empty() {
        record.labels.title.clone_from(&metadata.name);
    }
}

#[cfg(test)]
mod tests {
    use super::{Active, Args, Labels, Library, MAX_ACTIVE_TORRENTS, PendingResolution, Source};
    use crate::metainfo::torrent_envelope;
    use anyhow::Result;

    fn source(index: usize) -> Result<Source> {
        let info = format!(
            "d6:lengthi5e4:name7:{index:03}.mp412:piece lengthi16384e6:pieces20:12345678901234567890e"
        );
        Source::from_bytes(torrent_envelope(info.as_bytes(), &[]))
    }

    #[tokio::test]
    async fn capacity_preserves_temporary_entries_readers_and_playback_links() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut args = Args::local(0, directory.path())?;
        args.offline = true;
        let library = Library::open(args)?;
        let mut held = Vec::new();
        for index in 0..MAX_ACTIVE_TORRENTS {
            held.push(
                library
                    .add(source(index)?, Labels::default(), index != 0)
                    .await?,
            );
        }
        let temporary = held.remove(0).hash.clone();
        let ticket = held.remove(0);
        let ticket_hash = ticket.hash.clone();
        let lease = ticket.retain_metadata();
        drop(ticket);
        let next = source(MAX_ACTIVE_TORRENTS)?;
        let hash = next.hash.clone();
        assert!(library.add(next, Labels::default(), true).await.is_err());
        assert!(!library.contains(&hash));
        assert!(library.active(&ticket_hash).is_some());
        assert!(library.active(&temporary).is_some());

        drop(lease);
        library
            .add(source(MAX_ACTIVE_TORRENTS)?, Labels::default(), true)
            .await?;
        assert!(library.status(&ticket_hash).unwrap().in_database());
        assert!(library.active(&temporary).is_some());
        for reader in held {
            assert_eq!(reader.metadata().await?.hash, reader.hash);
        }
        library.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn interrupted_metadata_lookup_wakes_existing_and_future_readers() {
        let active = Active::new("0".repeat(40), None);
        let pending = PendingResolution(&active);
        let mut waiting = std::pin::pin!(active.metadata());
        assert!(futures_util::poll!(&mut waiting).is_pending());
        drop(pending);

        let error = waiting.await.unwrap_err();
        assert_eq!(error.to_string(), "metadata lookup interrupted");
        assert_eq!(
            active.metadata().await.unwrap_err().to_string(),
            error.to_string()
        );
    }

    #[tokio::test]
    async fn resolution_guard_preserves_explicit_errors_and_cancellation() {
        let active = Active::new("1".repeat(40), None);
        let pending = PendingResolution(&active);
        active.publish_metadata(Err("timeout".into()));
        drop(pending);
        assert_eq!(active.metadata().await.unwrap_err().to_string(), "timeout");

        let closed = Active::new("2".repeat(40), None);
        let pending = PendingResolution(&closed);
        closed.close().await;
        drop(pending);
        assert!(closed.metadata.get().is_none());
    }
}
