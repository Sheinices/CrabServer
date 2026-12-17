use std::collections::HashMap;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{App, episode};
use crate::{
    http::{
        media, playlist,
        search::{self, Catalog},
    },
    library::Status,
    links::hash_id,
    metainfo::{File, Labels},
    store::Viewed,
};

pub(super) struct Tool {
    name: &'static str,
    description: &'static str,
    required: &'static [&'static str],
    optional: &'static [&'static str],
    write: bool,
    destructive: bool,
    external: bool,
}

impl Tool {
    const fn read(
        name: &'static str,
        description: &'static str,
        required: &'static [&'static str],
        optional: &'static [&'static str],
    ) -> Self {
        Self {
            name,
            description,
            required,
            optional,
            write: false,
            destructive: false,
            external: false,
        }
    }

    const fn writes(self, destructive: bool) -> Self {
        Self {
            write: true,
            destructive,
            ..self
        }
    }

    const fn network(self) -> Self {
        Self {
            external: true,
            ..self
        }
    }

    fn schema(&self) -> Value {
        let mut properties = serde_json::Map::new();
        for &name in self.required.iter().chain(self.optional) {
            let prop = match name {
                "hash" => {
                    json!({
                        "type": "string",
                        "pattern": "^[a-fA-F0-9]{40}$",
                        "description": "Torrent info hash"
                    })
                }
                "link" => {
                    json!({
                        "type": "string",
                        "description": "Magnet URI, HTTP(S) .torrent URL, info hash or torrs:// token"
                    })
                }
                "timecode" => {
                    json!({
                        "type": "number",
                        "minimum": 0,
                        "description": "Playback position in seconds"
                    })
                }
                "file_index" if self.name == "unmark_viewed" => {
                    json!({
                        "type": "integer",
                        "description": "1-based file index. Omit or set to -1 to clear all marks for the torrent."
                    })
                }
                "file_index" => {
                    json!({
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based ID from get_torrent"
                    })
                }
                "save" => {
                    json!({
                        "type": "boolean",
                        "default": true,
                        "description": "Persist in the library"
                    })
                }
                "limit" => json!({"type": "integer", "minimum": 1, "maximum": 100}),
                "offset" => json!({"type": "integer", "minimum": 0}),
                "source" => json!({"type": "string", "enum": ["all", "rutor", "torznab"]}),
                "category" => {
                    json!({
                        "type": "string",
                        "description": "movie, tv, music, other or a custom category"
                    })
                }
                _ => json!({"type": "string"}),
            };
            properties.insert(name.to_owned(), prop);
        }
        json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": {
                "type": "object",
                "properties": properties,
                "required": self.required,
                "additionalProperties": false
            },
            "outputSchema": {"type": "object"},
            "annotations": {
                "readOnlyHint": !self.write,
                "destructiveHint": self.destructive,
                "idempotentHint": self.name != "add_torrent",
                "openWorldHint": self.external
            }
        })
    }

    pub(super) fn arguments(&self, value: Value) -> Result<Args> {
        let fields = value.as_object().context("arguments must be an object")?;
        for &key in self.required {
            ensure!(fields.contains_key(key), "missing required argument {key}");
        }
        for (key, value) in fields {
            ensure!(
                self.required.contains(&key.as_str()) || self.optional.contains(&key.as_str()),
                "unexpected argument {key}"
            );
            ensure!(!value.is_null(), "null value for {key}");
        }
        let mut args: Args = serde_json::from_value(value)?;
        if let Some(hash) = &mut args.hash {
            ensure!(hash.len() == 40, "expected a 40-character hash");
            *hash = hash_id(hash)?;
        }
        ensure!(
            args.limit.is_none_or(|n| (1..=100).contains(&n)),
            "limit must be between 1 and 100"
        );
        ensure!(args.timecode >= 0.0, "negative playback position");
        if let Some(index) = args.file_index {
            ensure!(
                index >= 1 || (self.name == "unmark_viewed" && index == -1),
                "expected a 1-based file index"
            );
        }
        Ok(args)
    }
}

const TOOLS: &[Tool] = &[
    Tool::read(
        "get_server_info",
        "Get the server version, URL, categories and enabled features.",
        &[],
        &[],
    ),
    Tool::read(
        "list_torrents",
        "List the library filtered by category or title.",
        &[],
        &["category", "search", "limit", "offset"],
    ),
    Tool::read(
        "get_torrent",
        "Get files, watch marks, episode numbers and playback URLs.",
        &["hash"],
        &["limit", "offset"],
    )
    .network(),
    Tool::read(
        "add_torrent",
        "Add a torrent and wait for its metadata. Saved by default.",
        &["link"],
        &["title", "category", "poster", "save"],
    )
    .writes(false)
    .network(),
    Tool::read(
        "update_torrent",
        "Change selected library labels.",
        &["hash"],
        &["title", "category", "poster"],
    )
    .writes(false),
    Tool::read(
        "remove_torrent",
        "Permanently remove a torrent from the library and stop its streams.",
        &["hash"],
        &[],
    )
    .writes(true),
    Tool::read(
        "drop_torrent",
        "Stop streams and release the cache. Saved entries remain in the library.",
        &["hash"],
        &[],
    )
    .writes(true),
    Tool::read(
        "get_play_url",
        "Get direct playback URLs for one file.",
        &["hash", "file_index"],
        &[],
    )
    .network(),
    Tool::read(
        "get_playlist_url",
        "Get an M3U URL for one torrent, a category or the entire library.",
        &[],
        &["hash", "category"],
    ),
    Tool::read(
        "list_viewed",
        "List file watch marks and playback positions.",
        &[],
        &["hash", "limit", "offset"],
    ),
    Tool::read(
        "mark_viewed",
        "Mark a file as watched, optionally recording its playback position.",
        &["hash", "file_index"],
        &["timecode"],
    )
    .writes(false),
    Tool::read(
        "unmark_viewed",
        "Remove a file watch mark. Omitting file_index clears the torrent history.",
        &["hash"],
        &["file_index"],
    )
    .writes(true),
    Tool::read(
        "get_next_unwatched",
        "Find the next unwatched episode, defaulting to TV shows. Skips samples.",
        &[],
        &["hash", "category", "query"],
    ),
    Tool::read(
        "search_torrents",
        "Search enabled indexers for a title.",
        &["query"],
        &["source", "limit", "offset"],
    )
    .network(),
];

pub(super) fn find(name: &str) -> Option<&'static Tool> {
    TOOLS.iter().find(|tool| tool.name == name)
}

pub(super) fn list() -> Vec<Value> {
    TOOLS.iter().map(Tool::schema).collect()
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Args {
    pub hash: Option<String>,
    link: String,
    title: Option<String>,
    pub category: Option<String>,
    poster: Option<String>,
    save: Option<bool>,
    search: String,
    pub query: String,
    source: String,
    file_index: Option<i32>,
    timecode: f64,
    limit: Option<usize>,
    offset: usize,
}

impl Args {
    fn hash(&self) -> Result<&str> {
        self.hash.as_deref().context("hash is required")
    }

    fn page<T: Serialize>(&self, key: &str, total: usize, items: impl Iterator<Item = T>) -> Value {
        let limit = self.limit.unwrap_or(25);
        let values: Vec<_> = items.skip(self.offset).take(limit).collect();
        let next = self.offset.saturating_add(values.len());
        json!({
            (key):values,
            "count": values.len(),
            "total_count": total,
            "has_more": next < total,
            "offset": self.offset,
            "next_offset": (next < total).then_some(next)
        })
    }
}

fn summary(item: &Status) -> Value {
    json!({
        "title": item.labels.title,
        "category": item.labels.category,
        "poster": item.labels.poster,
        "hash": item.hash,
        "name": item.name,
        "stat": item.stat_string,
        "size": item.torrent_size,
        "loaded_size": item.transfer.loaded_size,
        "file_count": item.file_stats.as_ref().map_or(0, |f| f.len()),
        "saved": item.saved
    })
}

pub(super) fn category_matches(name: &str, wanted: &str) -> bool {
    match wanted {
        "" | "all" => true,
        "uncategorized" => name.is_empty(),
        _ => name.eq_ignore_ascii_case(wanted),
    }
}

fn play(base: &str, hash: &str, file: &File) -> Value {
    json!({
        "play_url": playlist::url(base, hash, file),
        "short_play_url": format!("{base}/play/{hash}/{}", file.id),
        "file_path": file.path
    })
}

async fn torrent(app: &App, base: &str, hash: &str, args: &Args) -> Result<Value> {
    let active = app.library.acquire(hash).await?;
    let meta = active.metadata().await?;
    let status = app.library.status(hash).context("torrent removed")?;
    let viewed: HashMap<_, _> = app
        .library
        .store
        .viewed(Some(hash))?
        .into_iter()
        .map(|v| (v.file_index as usize, v.timecode))
        .collect();
    let files = meta.files.iter().map(|file| {
        let mut info = json!({
            "id": file.id,
            "path": file.path,
            "length": file.length,
            "mime": media::mime(file),
            "viewed": viewed.contains_key(&file.id),
            "timecode": viewed.get(&file.id).copied().unwrap_or_default(),
            "play_url": playlist::url(base, hash, file)
        });
        if let Some(number) = episode::parse(&file.path) {
            number.attach(&mut info);
        }
        info
    });
    let mut result = summary(&status);
    let mut page = args.page("files", meta.files.len(), files);
    result
        .as_object_mut()
        .unwrap()
        .append(page.as_object_mut().unwrap());
    result["playlist_url"] = json!(format!("{base}/playlist?hash={hash}"));
    Ok(result)
}

pub(super) async fn execute(app: &App, base: &str, name: &str, args: Args) -> Result<Value> {
    let library = &app.library;
    let settings = library.settings();
    if library.args.rdb && find(name).is_some_and(|tool| tool.write) {
        bail!("read-only database");
    }
    match name {
        "get_server_info" => Ok(json!({
            "name": "CrabServer",
            "version": env!("CARGO_PKG_VERSION"),
            "mcp_endpoint": format!("{base}/mcp"),
            "base_url": base,
            "categories": ["movie", "tv", "music", "other"],
            "auth_required": library.args.httpauth,
            "read_only": library.args.rdb,
            "rutor_search": settings.enable_rutor_search,
            "torznab_search": settings.enable_torznab_search,
            "track_timecode": settings.track_timecode
        })),
        "list_torrents" => {
            let category = args.category.as_deref().unwrap_or_default();
            let query = args.search.to_lowercase();
            let mut list = library.list();
            list.retain(|item| {
                category_matches(&item.labels.category, category)
                    && item.labels.title.to_lowercase().contains(&query)
            });
            Ok(args.page("torrents", list.len(), list.iter().map(summary)))
        }
        "get_torrent" => torrent(app, base, args.hash()?, &args).await,
        "add_torrent" => {
            let _slot = app
                .imports
                .try_acquire()
                .context("too many pending imports")?;
            let source = app.resolve_link(&args.link).await?;
            let labels = Labels {
                title: args.title.clone().unwrap_or_default(),
                category: args.category.clone().unwrap_or_default(),
                poster: args.poster.clone().unwrap_or_default(),
                ..Default::default()
            };
            let active = library
                .add(source, labels, args.save.unwrap_or(true))
                .await?;
            torrent(app, base, &active.hash, &args).await
        }
        "update_torrent" => {
            let hash = args.hash()?;
            let mut labels = library.record(hash)?.context("torrent not found")?.labels;
            if let Some(title) = &args.title {
                labels.title.clone_from(title);
            }
            if let Some(poster) = &args.poster {
                labels.poster.clone_from(poster);
            }
            if let Some(category) = &args.category {
                labels.category.clone_from(category);
            }
            library.set(hash, labels).await?;
            let status = library.status(hash).context("torrent removed")?;
            Ok(summary(&status))
        }
        "drop_torrent" | "remove_torrent" => {
            let hash = args.hash()?;
            library.remove(Some(hash), name == "drop_torrent").await?;
            Ok(json!({"ok": true, "hash": hash}))
        }
        "get_play_url" => {
            let hash = args.hash()?;
            let id = args.file_index.context("file_index is required")? as usize;
            let active = library.acquire(hash).await?;
            let metadata = active.metadata().await?;
            let file = metadata
                .file(id)
                .context("invalid index. Use get_torrent for file IDs")?;
            let mut result = play(base, hash, file);
            result["title"] = json!(
                library
                    .record(hash)?
                    .context("torrent removed")?
                    .labels
                    .title
            );
            Ok(result)
        }
        "get_playlist_url" => {
            let mut url = format!("{base}/playlistall/all.m3u");
            if let Some(hash) = args.hash {
                url = format!("{base}/playlist?hash={hash}");
            } else if let Some(category) = args.category {
                url.push_str("?category=");
                url.extend(url::form_urlencoded::byte_serialize(category.as_bytes()));
            }
            Ok(json!({"playlist_url": url}))
        }
        "list_viewed" => {
            let viewed = library.store.viewed(args.hash.as_deref())?;
            Ok(args.page("viewed", viewed.len(), viewed.into_iter()))
        }
        "mark_viewed" | "unmark_viewed" => {
            let hash = args.hash()?;
            let index = args.file_index.unwrap_or(-1);
            if name == "unmark_viewed" {
                library.store.forget(hash.into(), index).await?;
            } else {
                let viewed = Viewed {
                    hash: hash.into(),
                    file_index: index,
                    timecode: if settings.track_timecode {
                        args.timecode
                    } else {
                        0.0
                    },
                };
                library.store.mark(viewed, false).await?;
            }
            Ok(json!({"ok": true, "hash": hash}))
        }
        "get_next_unwatched" => episode::next(library, base, &args).await,
        "search_torrents" => {
            ensure!(!args.query.trim().is_empty(), "query is required");
            let (rutor, torznab) = match args.source.as_str() {
                "all" | "" => (true, true),
                "rutor" => (true, false),
                "torznab" => (false, true),
                _ => bail!("source must be all, rutor or torznab"),
            };
            let mut hits = Vec::new();
            if rutor && settings.enable_rutor_search {
                hits.extend(search::run(app, Catalog::Rutor, &args.query, None).await?);
            }
            if torznab && settings.enable_torznab_search {
                hits.extend(search::run(app, Catalog::Torznab, &args.query, None).await?);
            }
            let mut page = args.page("results", hits.len(), hits.iter().map(search::Hit::compact));
            if !(rutor && settings.enable_rutor_search || torznab && settings.enable_torznab_search)
            {
                page["message"] = json!("Search is disabled in settings");
            }
            Ok(page)
        }
        _ => bail!("unknown tool"),
    }
}
