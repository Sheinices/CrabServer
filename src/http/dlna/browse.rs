use std::{collections::BTreeMap, fmt::Write};

use percent_encoding::percent_decode_str;
use serde::Deserialize;

use super::{App, Result, escape, media, playlist};
use crate::{library::Status, links::hash_id, metainfo::File};

#[derive(Deserialize)]
pub(super) struct Envelope {
    #[serde(rename = "Body")]
    pub body: Body,
}

#[derive(Deserialize)]
pub(super) struct Body {
    #[serde(rename = "Browse")]
    pub browse: Browse,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct Browse {
    #[serde(rename = "ObjectID")]
    object_id: String,
    browse_flag: String,
    #[serde(default)]
    starting_index: usize,
    #[serde(default)]
    requested_count: usize,
    #[serde(default)]
    sort_criteria: String,
}

struct Node {
    id: String,
    parent: String,
    title: String,
    resource: Option<Resource>,
    count: Option<usize>,
}

struct Resource {
    url: String,
    mime: &'static str,
    size: u64,
}

fn xml_text(value: &str) -> String {
    escape(&value.replace(char::is_control, " "))
}

fn category(item: &Status) -> String {
    match item.labels.category.trim().to_lowercase().as_str() {
        "" => "uncategorized".into(),
        name => name.to_owned(),
    }
}

fn category_title(name: &str) -> &str {
    match name {
        "movie" => "Movies",
        "tv" => "TV Shows",
        "music" => "Music",
        "other" => "Other",
        "uncategorized" => "Uncategorized",
        _ => name,
    }
}

impl Node {
    fn folder(id: &str, parent: &str, title: &str, count: Option<usize>) -> Self {
        Self {
            id: playlist::encode(id),
            parent: playlist::encode(parent),
            title: title.into(),
            resource: None,
            count,
        }
    }

    fn torrent(item: &Status) -> Self {
        let title = if item.labels.title.is_empty() {
            &item.hash
        } else {
            &item.labels.title
        };
        Self::folder(
            &format!("/{}", item.hash),
            &format!("/TR/{}", category(item)),
            title,
            None,
        )
    }

    fn file(base: &str, hash: &str, file: &File) -> Self {
        Self {
            id: format!("%2F{hash}%2F{}", file.id),
            parent: format!("%2F{hash}"),
            title: file.basename().to_owned(),
            resource: Some(Resource {
                url: playlist::url(base, hash, file),
                mime: media::mime(file),
                size: file.length,
            }),
            count: None,
        }
    }

    fn write(&self, out: &mut String) {
        let id = xml_text(&self.id);
        let parent = xml_text(&self.parent);
        let title = xml_text(&self.title);
        let attrs = format!(r#"id="{id}" parentID="{parent}" restricted="1""#);
        if let Some(resource) = &self.resource {
            let mime = resource.mime;
            let size = resource.size;
            let url = xml_text(&resource.url);
            let kind = if mime.starts_with("video/") {
                "videoItem"
            } else {
                "audioItem"
            };
            let _ = write!(
                out,
                r#"<item {attrs}><dc:title>{title}</dc:title><upnp:class>object.item.{kind}</upnp:class><res size="{size}" protocolInfo="http-get:*:{mime}:DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000">{url}</res></item>"#
            );
        } else {
            let count = self
                .count
                .map(|n| format!(r#" childCount="{n}""#))
                .unwrap_or_default();
            let _ = write!(
                out,
                r#"<container {attrs}{count}><dc:title>{title}</dc:title><upnp:class>object.container.storageFolder</upnp:class></container>"#
            );
        }
    }
}

impl Browse {
    pub fn valid(&self) -> bool {
        matches!(
            self.browse_flag.as_str(),
            "BrowseDirectChildren" | "BrowseMetadata"
        ) && self.object_id.len() <= 1024
            && matches!(self.sort_criteria.as_str(), "" | "+dc:title" | "-dc:title")
    }

    pub async fn render(&self, app: &App, base: &str) -> Result<Option<String>> {
        let Ok(path) = percent_decode_str(&self.object_id).decode_utf8() else {
            return Ok(None);
        };
        let metadata = self.browse_flag == "BrowseMetadata";
        let Some(mut rows) = nodes(app, base, &path, metadata).await? else {
            return Ok(None);
        };
        if !self.sort_criteria.is_empty() {
            rows.sort_by(|a, b| a.title.cmp(&b.title));
            if self.sort_criteria.starts_with('-') {
                rows.reverse();
            }
        }
        let total = rows.len();
        let limit = if self.requested_count == 0 {
            500
        } else {
            self.requested_count.min(500)
        };
        let start = if metadata { 0 } else { self.starting_index };
        let mut didl = String::from(
            r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/">"#,
        );
        let mut returned = 0;
        for row in rows.iter().skip(start).take(limit) {
            row.write(&mut didl);
            returned += 1;
            if didl.len() >= 512 * 1024 {
                break;
            }
        }
        didl.push_str("</DIDL-Lite>");
        Ok(Some(format!(
            "<Result>{}</Result><NumberReturned>{returned}</NumberReturned>\
             <TotalMatches>{total}</TotalMatches><UpdateID>{}</UpdateID>",
            escape(&didl),
            app.library.revision()
        )))
    }
}

async fn nodes(app: &App, base: &str, path: &str, metadata: bool) -> Result<Option<Vec<Node>>> {
    if path == "0" || path == "/" {
        let node = if metadata {
            Node::folder("0", "-1", &app.library.settings().friendly_name, Some(1))
        } else {
            Node::folder("/TR", "0", "Torrents", None)
        };
        return Ok(Some(vec![node]));
    }
    if path == "/TR" {
        let mut counts = BTreeMap::<String, usize>::new();
        for row in app.library.list() {
            *counts.entry(category(&row)).or_default() += 1;
        }
        if metadata {
            return Ok(Some(vec![Node::folder(
                "/TR",
                "0",
                "Torrents",
                Some(counts.len()),
            )]));
        }
        let rows = counts
            .into_iter()
            .map(|(name, count)| {
                Node::folder(
                    &format!("/TR/{name}"),
                    "/TR",
                    category_title(&name),
                    Some(count),
                )
            })
            .collect();
        return Ok(Some(rows));
    }
    if let Some(name) = path.strip_prefix("/TR/") {
        let rows: Vec<_> = app
            .library
            .list()
            .iter()
            .filter(|item| category(item) == name)
            .map(Node::torrent)
            .collect();
        if metadata && !rows.is_empty() {
            return Ok(Some(vec![Node::folder(
                path,
                "/TR",
                category_title(name),
                Some(rows.len()),
            )]));
        }
        return Ok((!rows.is_empty()).then_some(rows));
    }
    let path = path.trim_start_matches('/');
    let (hash, file_id) = path
        .split_once('/')
        .map_or((path, None), |(h, f)| (h, Some(f)));
    let Ok(hash) = hash_id(hash) else {
        return Ok(None);
    };
    let Some(status) = app.library.status(&hash) else {
        return Ok(None);
    };
    if metadata && file_id.is_none() {
        return Ok(Some(vec![Node::torrent(&status)]));
    }
    let Ok(active) = app.library.acquire(&hash).await else {
        return Ok(None);
    };
    let files = match active.metadata().await {
        Ok(meta) => meta,
        Err(_) => return Ok(None),
    };
    let valid = |file: &File| playlist::playable(file) && media::check_size(app, file).is_ok();
    if let Some(id) = file_id {
        let file = id
            .parse()
            .ok()
            .and_then(|id| files.file(id))
            .filter(|file| valid(file));
        return Ok(file
            .filter(|_| metadata)
            .map(|file| vec![Node::file(base, &hash, file)]));
    }
    Ok(Some(
        files
            .files
            .iter()
            .filter(|file| valid(file))
            .map(|file| Node::file(base, &hash, file))
            .collect(),
    ))
}
