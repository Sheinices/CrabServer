mod rutor;
mod torznab;
mod update;

pub(super) use update::{Updates, request_update};

use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, ensure};
use axum::{
    Json,
    body::Bytes,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use super::{ApiError, App, Result, decode};
use crate::{config::Indexer, links::Source};

const LIMIT: usize = 200;

#[derive(Default, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub(super) struct Hit {
    title: String,
    name: String,
    names: Option<Vec<String>>,
    categories: String,
    size: String,
    create_date: String,
    tracker: String,
    link: String,
    year: i32,
    peer: u32,
    seed: u32,
    magnet: String,
    hash: String,
    #[serde(rename = "IMDBID")]
    imdbid: String,
    video_quality: i32,
    audio_quality: i32,
}

impl Hit {
    pub(super) fn label(&self) -> &str {
        if self.title.trim().is_empty() {
            &self.name
        } else {
            &self.title
        }
    }

    pub(super) fn source(&self) -> Option<&str> {
        [&self.magnet, &self.link, &self.hash]
            .into_iter()
            .map(String::as_str)
            .find(|value| !value.is_empty())
    }

    pub(super) fn compact(&self) -> Value {
        json!({
            "title": self.title,
            "magnet": self.magnet,
            "link": self.link,
            "hash": self.hash,
            "size": self.size,
            "seed": self.seed,
            "peer": self.peer,
            "tracker": self.tracker,
            "categories": self.categories,
            "year": self.year,
            "imdb_id": self.imdbid
        })
    }
}

pub(super) struct Searches {
    slots: Semaphore,
    local: Arc<Semaphore>,
    links: parking_lot::Mutex<VecDeque<Download>>,
}

struct Download {
    token: String,
    url: String,
    created: Instant,
}

impl Searches {
    pub fn new() -> Self {
        Self {
            slots: Semaphore::new(4),
            local: Arc::new(Semaphore::new(1)),
            links: parking_lot::Mutex::default(),
        }
    }

    // Jackett and Prowlarr can include their API key in enclosure URLs.
    // Expose an expiring handle accepted by /torrents and /stream instead.
    fn protect_links(&self, results: &mut [Hit]) {
        let mut links = self.links.lock();
        for item in results {
            if !item.magnet.is_empty() && Source::parse(&item.magnet, false).is_err() {
                item.magnet.clear();
            }
            if !item.magnet.is_empty() {
                item.link.clone_from(&item.magnet);
                continue;
            }
            if item.link.len() > 8192
                || !(item.link.starts_with("https://") || item.link.starts_with("http://"))
            {
                item.link.clear();
                continue;
            }
            let token = format!("crab://index/{}", uuid::Uuid::new_v4().simple());
            links.push_front(Download {
                url: std::mem::replace(&mut item.link, token.clone()),
                token,
                created: Instant::now(),
            });
        }
        links.truncate(512);
    }
}

impl App {
    pub(super) async fn resolve_link(&self, value: &str) -> anyhow::Result<Source> {
        let download;
        let link = if value.starts_with("crab://index/") {
            let links = self.searches.links.lock();
            let entry = links
                .iter()
                .find(|entry| entry.token == value)
                .filter(|entry| entry.created.elapsed() < Duration::from_secs(900))
                .context("search result expired")?;
            download = entry.url.clone();
            &download
        } else {
            value
        };
        Source::resolve_link(link, self.library.args.allow_local_sources).await
    }
}

#[derive(Deserialize)]
pub struct Params {
    query: Option<String>,
    index: Option<i32>,
}

#[derive(Clone, Copy)]
pub(super) enum Catalog {
    Rutor,
    Torznab,
}

pub(super) async fn run(
    app: &App,
    source: Catalog,
    query: &str,
    index: Option<usize>,
) -> anyhow::Result<Vec<Hit>> {
    let _slot = app.searches.slots.try_acquire()?;
    let settings = app.library.settings();
    ensure!(query.len() <= 1024, "search query too long");
    match source {
        Catalog::Rutor => {
            ensure!(settings.enable_rutor_search, "RuTor search disabled");
            let path = app.library.args.path.join("rutor.ls");
            if !path.try_exists()? || query.trim().is_empty() {
                return Ok(Vec::new());
            }
            let slot = app.searches.local.clone().try_acquire_owned()?;
            let query = query.to_owned();
            tokio::task::spawn_blocking(move || {
                let _slot = slot;
                rutor::search(&path, &query)
            })
            .await?
        }
        Catalog::Torznab => {
            ensure!(settings.enable_torznab_search, "Torznab search disabled");
            let mut hits = torznab::search(
                &settings.torznab_urls,
                query,
                index,
                app.library.args.allow_local_sources,
            )
            .await;
            app.searches.protect_links(&mut hits);
            Ok(hits)
        }
    }
}

async fn search(app: &App, source: Catalog, params: Params) -> Result<Response> {
    let settings = app.library.settings();
    let enabled = match source {
        Catalog::Torznab => settings.enable_torznab_search,
        Catalog::Rutor => settings.enable_rutor_search,
    };
    if !enabled {
        return Ok((StatusCode::BAD_REQUEST, Json(json!([]))).into_response());
    }
    let raw = params.query.unwrap_or_default();
    let query = percent_decode_str(&raw).decode_utf8_lossy();
    let index = params.index.and_then(|idx| usize::try_from(idx).ok());
    let hits = run(app, source, &query, index)
        .await
        .map_err(ApiError::busy)?;
    Ok(Json(hits).into_response())
}

pub async fn rutor(State(app): State<App>, Query(params): Query<Params>) -> Result<Response> {
    search(&app, Catalog::Rutor, params).await
}

pub async fn torznab(State(app): State<App>, Query(params): Query<Params>) -> Result<Response> {
    search(&app, Catalog::Torznab, params).await
}

#[derive(Deserialize)]
struct Test {
    host: String,
    #[serde(default)]
    key: String,
}

pub async fn test(State(app): State<App>, body: Bytes) -> Result<Json<Value>> {
    let req: Test = decode(&body)?;
    let _slot = app.searches.slots.try_acquire().map_err(ApiError::busy)?;
    let config = Indexer {
        host: req.host,
        key: req.key,
        ..Default::default()
    };
    match torznab::test(&config, app.library.args.allow_local_sources).await {
        Ok(()) => Ok(Json(json!({"success": true}))),
        Err(error) => Ok(Json(json!({"success": false, "error": error.to_string()}))),
    }
}
