use std::{
    collections::HashMap,
    hash::{BuildHasher, RandomState},
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};

use fuser::{Errno, FileAttr, FileType, INodeNo};
use sha1::{Digest, Sha1};

use crate::library::tree::Node;

pub(super) const TTL: Duration = Duration::from_secs(1);

pub(super) struct Inode {
    pub id: INodeNo,
    pub parent: INodeNo,
    pub path: Vec<String>,
    pub node: Node,
}

impl Inode {
    pub fn attr(&self) -> FileAttr {
        let timestamp = UNIX_EPOCH + Duration::from_secs(self.node.timestamp.min(253402300799));
        let (kind, perm, size, nlink) = match &self.node.file {
            Some(file) => (FileType::RegularFile, 0o400, file.length, 1),
            None => (FileType::Directory, 0o500, 4096, 2),
        };
        FileAttr {
            ino: self.id,
            size,
            blocks: size.div_ceil(512),
            atime: timestamp,
            mtime: timestamp,
            ctime: timestamp,
            crtime: timestamp,
            kind,
            perm,
            nlink,
            uid: rustix::process::geteuid().as_raw(),
            gid: rustix::process::getegid().as_raw(),
            rdev: 0,
            blksize: 131072,
            flags: 0,
        }
    }
}

pub(super) struct Child {
    pub id: INodeNo,
    pub name: String,
    pub node: Node,
}

impl Child {
    pub fn kind(&self) -> FileType {
        if self.node.file.is_some() {
            FileType::RegularFile
        } else {
            FileType::Directory
        }
    }
}

/// Keep long UTF-8 components addressable on hosts with a 255-byte name limit.
/// The unmodified name is used to resolve the virtual path in the library.
fn display_name(name: &str) -> String {
    if name.len() <= 255 {
        return name.to_owned();
    }
    let extension = name
        .rfind('.')
        .map(|i| &name[i..])
        .filter(|s| s.len() <= 16)
        .unwrap_or("");
    let digest = hex::encode(Sha1::digest(name.as_bytes()));
    let prefix = &name[..name.floor_char_boundary(218)];
    format!("{prefix} [{}]{extension}", &digest[..16])
}

/// The kernel owns lookup references. Merely enumerating a directory does
/// not pin all its children in this map.
pub(super) struct Index {
    salt: RandomState,
    entries: HashMap<INodeNo, (Arc<Inode>, u64)>,
}

impl Index {
    pub fn new() -> Self {
        let root = Inode {
            id: INodeNo::ROOT,
            parent: INodeNo::ROOT,
            path: vec![],
            node: Node::folder("CrabServer".into()),
        };
        Self {
            salt: RandomState::new(),
            entries: HashMap::from([(INodeNo::ROOT, (Arc::new(root), 1))]),
        }
    }

    pub fn get(&self, id: INodeNo) -> Result<Arc<Inode>, Errno> {
        self.entries
            .get(&id)
            .map(|(entry, _)| entry.clone())
            .ok_or(Errno::ESTALE)
    }

    pub fn children(&self, parent: INodeNo, nodes: Vec<Node>) -> Vec<Child> {
        nodes
            .into_iter()
            .map(|node| {
                let hash =
                    self.salt
                        .hash_one((parent, &node.name, &node.hash, node.file.is_some()));
                Child {
                    id: INodeNo(hash.max(2)),
                    name: display_name(&node.name),
                    node,
                }
            })
            .collect()
    }

    pub fn remember(&mut self, parent: &Inode, item: &Child) -> Result<Arc<Inode>, Errno> {
        if let Some((current, count)) = self.entries.get_mut(&item.id) {
            if current.parent != parent.id
                || current.node.name != item.node.name
                || current.node.hash != item.node.hash
            {
                return Err(Errno::EIO);
            }
            *count += 1;
            return Ok(current.clone());
        }
        let mut path = parent.path.clone();
        path.push(item.node.name.clone());
        let inode = Arc::new(Inode {
            id: item.id,
            parent: parent.id,
            path,
            node: item.node.clone(),
        });
        self.entries.insert(item.id, (inode.clone(), 1));
        Ok(inode)
    }

    pub fn forget(&mut self, id: INodeNo, n: u64) {
        if let Some((_, count)) = self.entries.get_mut(&id)
            && id != INodeNo::ROOT
        {
            *count = count.saturating_sub(n);
            if *count == 0 {
                self.entries.remove(&id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_components_are_distinct_and_keep_the_extension() {
        let prefix = "Актёр".repeat(36);
        let first = display_name(&format!("{prefix} 1.mkv"));
        assert_ne!(first, display_name(&format!("{prefix} 2.mkv")));
        assert!(first.len() <= 255);
        assert!(first.ends_with(".mkv"));
    }

    #[test]
    fn readdir_does_not_pin_names_and_lookups_release_after_forget() -> Result<(), Errno> {
        let mut index = Index::new();
        let root = index.get(INodeNo::ROOT)?;
        let children = index.children(root.id, vec![Node::folder("Кино".into())]);
        let child = &children[0];
        assert!(index.get(child.id).is_err());
        let a = index.remember(&root, child)?;
        let b = index.remember(&root, child)?;
        assert_eq!(a.id, b.id);
        index.forget(child.id, 1);
        assert_eq!(index.get(child.id)?.path, ["Кино"]);
        index.forget(child.id, 1);
        assert!(index.get(child.id).is_err());
        Ok(())
    }
}
