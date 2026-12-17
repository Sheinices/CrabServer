//! Virtual directory shared by WebDAV and FUSE. Directory names are labels,
//! never paths on the host. Listing categories and titles is passive.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use super::{Entry, Library};
use crate::metainfo::{File, Record};

#[derive(Debug)]
pub(crate) enum LookupError {
    Missing,
    Unavailable(anyhow::Error),
}

#[derive(Clone)]
pub(crate) struct Node {
    pub name: String,
    pub timestamp: u64,
    pub hash: Option<String>,
    pub file: Option<File>,
}

impl Node {
    pub fn folder(name: String) -> Self {
        Self {
            name,
            timestamp: 477033600,
            hash: None,
            file: None,
        }
    }
}

fn clean(name: &str, fallback: &str) -> String {
    let name = name.replace(['/', '\\'], "_").replace(char::is_control, "");
    match name.trim() {
        "" | "." | ".." => fallback.to_owned(),
        value => value.to_owned(),
    }
}

fn category(item: &Record) -> String {
    clean(&item.labels.category, "other")
}

fn children(items: &HashMap<String, Entry>, category_name: &str, active_only: bool) -> Vec<Node> {
    let mut duplicates = HashMap::new();
    let mut entries: Vec<_> = items
        .values()
        .filter(|entry| {
            !active_only
                || entry
                    .active
                    .as_ref()
                    .and_then(|active| active.metadata.get())
                    .is_some_and(Result::is_ok)
        })
        .map(|entry| &entry.record)
        .filter(|item| category(item) == category_name)
        .map(|item| {
            let name = clean(&item.labels.title, &item.hash);
            *duplicates.entry(name.clone()).or_insert(0_u32) += 1;
            Node {
                name,
                timestamp: item.timestamp,
                hash: Some(item.hash.clone()),
                file: None,
            }
        })
        .collect();
    entries.sort_by(|a, b| {
        b.timestamp
            .cmp(&a.timestamp)
            .then_with(|| b.name.cmp(&a.name))
            .then_with(|| a.hash.cmp(&b.hash))
    });
    for node in &mut entries {
        if duplicates[&node.name] > 1
            && let Some(hash) = &node.hash
        {
            node.name.push_str(&format!(" [{}]", &hash[..8]));
        }
    }
    entries
}

fn directory(library: &Library, path: &[String]) -> Result<(Node, Vec<Node>), LookupError> {
    let active_only = library.settings().show_fs_active_torr;
    let items = library.entries.read();
    let Some(cat) = path.first() else {
        let categories: BTreeMap<_, _> = items
            .values()
            .map(|entry| {
                let name = category(&entry.record);
                (name.clone(), Node::folder(name))
            })
            .collect();
        return Ok((
            Node::folder("CrabServer".into()),
            categories.into_values().collect(),
        ));
    };
    if !items.values().any(|entry| category(&entry.record) == *cat) {
        return Err(LookupError::Missing);
    }
    let titles = children(&items, cat, active_only);
    let Some(title) = path.get(1) else {
        return Ok((Node::folder(cat.clone()), titles));
    };
    let folder = titles
        .into_iter()
        .find(|node| node.name == *title)
        .ok_or(LookupError::Missing)?;
    Ok((folder, Vec::new()))
}

pub(crate) async fn lookup(
    library: &Arc<Library>,
    path: &[String],
    list: bool,
) -> Result<(Node, Vec<Node>), LookupError> {
    let (folder, entries) = directory(library, path)?;
    if path.len() < 2 || (path.len() == 2 && !list) {
        return Ok((folder, entries));
    }
    let hash = folder.hash.as_deref().ok_or(LookupError::Missing)?;
    let active = library
        .acquire(hash)
        .await
        .map_err(|_| LookupError::Missing)?;
    let meta = active.metadata().await.map_err(LookupError::Unavailable)?;
    let relative = path[2..].join("/");
    let prefix = if relative.is_empty() {
        String::new()
    } else {
        format!("{relative}/")
    };
    let root = format!("{}/", meta.name);
    let mut entries = BTreeMap::new();
    for file in meta.files.iter() {
        let name = file.path.strip_prefix(&root).unwrap_or(&file.path);
        if name == relative {
            let file = Node {
                name: file.basename().to_owned(),
                hash: Some(hash.to_owned()),
                timestamp: folder.timestamp,
                file: Some(file.clone()),
            };
            return Ok((file, Vec::new()));
        }
        if !list && !relative.is_empty() && !entries.is_empty() {
            break;
        }
        let Some(tail) = name.strip_prefix(&prefix) else {
            continue;
        };
        let (part, nested) = tail
            .split_once('/')
            .map_or((tail, false), |(part, _)| (part, true));
        entries.entry(part).or_insert_with(|| Node {
            name: part.to_owned(),
            timestamp: folder.timestamp,
            hash: Some(hash.to_owned()),
            file: (!nested).then(|| file.clone()),
        });
    }
    if entries.is_empty() {
        return Err(LookupError::Missing);
    }
    Ok((
        Node {
            name: path.last().unwrap().clone(),
            ..folder
        },
        entries.into_values().collect(),
    ))
}
