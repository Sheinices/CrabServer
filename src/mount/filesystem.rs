use std::{
    collections::HashMap,
    ffi::OsStr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use fuser::{
    Errno, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, LockOwner,
    OpenAccMode, OpenFlags, ReplyAttr, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry,
    ReplyOpen, Request,
};
use parking_lot::Mutex;
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

use super::{
    index::{Child, Index, Inode, TTL},
    stream::Stream,
};
use crate::library::{Library, tree};

struct Directory {
    inode: Arc<Inode>,
    created: Instant,
    items: Vec<Child>,
}

impl Directory {
    fn list(&self, offset: u64, mut reply: ReplyDirectory) {
        let dots = [
            (self.inode.id, FileType::Directory, "."),
            (self.inode.parent, FileType::Directory, ".."),
        ];
        let files = self
            .items
            .iter()
            .map(|item| (item.id, item.kind(), item.name.as_str()));
        for (i, (id, kind, name)) in dots
            .into_iter()
            .chain(files)
            .enumerate()
            .skip(offset as usize)
        {
            if reply.add(id, i as u64 + 1, kind, name) {
                break;
            }
        }
        reply.ok();
    }
}

pub(super) struct TorrentFs {
    library: Arc<Library>,
    shutdown: CancellationToken,
    runtime: Handle,
    index: Mutex<Index>,
    next_handle: AtomicU64,
    files: Mutex<HashMap<FileHandle, Arc<Mutex<Stream>>>>,
    directories: Mutex<HashMap<FileHandle, Arc<Directory>>>,
    recent: Mutex<Option<Arc<Directory>>>,
}

impl TorrentFs {
    pub fn new(library: Arc<Library>, shutdown: CancellationToken) -> Self {
        Self {
            library,
            shutdown,
            runtime: Handle::current(),
            index: Mutex::new(Index::new()),
            next_handle: AtomicU64::new(1),
            files: Mutex::default(),
            directories: Mutex::default(),
            recent: Mutex::default(),
        }
    }

    fn handle(&self) -> FileHandle {
        FileHandle(self.next_handle.fetch_add(1, Ordering::Relaxed))
    }

    /// Synchronous callbacks run on the FUSE session threads. The async engine
    /// keeps its own runtime, including for single-threaded embedded servers.
    fn wait<T>(&self, future: impl Future<Output = Result<T, Errno>>) -> Result<T, Errno> {
        if !self.library.is_enabled() {
            return Err(Errno::EACCES);
        }
        self.runtime.block_on(async {
            tokio::select! {
                biased;
                _ = self.shutdown.cancelled() => Err(Errno::EINTR),
                result = future => result,
            }
        })
    }

    fn directory(&self, id: INodeNo) -> Result<Arc<Directory>, Errno> {
        if !self.library.is_enabled() {
            return Err(Errno::EACCES);
        }
        // Finder and file managers often stat every child immediately after
        // readdir. Share one listing for that burst instead of rescanning all files.
        if let Some(dir) = self.recent.lock().as_ref()
            && dir.inode.id == id
            && dir.created.elapsed() < TTL
        {
            return Ok(dir.clone());
        }
        let inode = self.index.lock().get(id)?;
        if inode.node.file.is_some() {
            return Err(Errno::ENOTDIR);
        }
        let (node, items) = self.wait(async {
            tree::lookup(&self.library, &inode.path, true)
                .await
                .map_err(|error| match error {
                    tree::LookupError::Missing => Errno::ENOENT,
                    tree::LookupError::Unavailable(_) => Errno::EIO,
                })
        })?;
        if node.hash != inode.node.hash {
            return Err(Errno::ESTALE);
        }
        let dir = Arc::new(Directory {
            inode,
            created: Instant::now(),
            items: self.index.lock().children(id, items),
        });
        *self.recent.lock() = Some(dir.clone());
        Ok(dir)
    }

    fn entry(&self, parent: INodeNo, name: &OsStr) -> Result<Arc<Inode>, Errno> {
        let dir = self.directory(parent)?;
        let item = dir
            .items
            .iter()
            .find(|item| name == OsStr::new(&item.name))
            .ok_or(Errno::ENOENT)?;
        self.index.lock().remember(&dir.inode, item)
    }

    fn open_file(&self, ino: INodeNo, flags: OpenFlags) -> Result<FileHandle, Errno> {
        if flags.acc_mode() != OpenAccMode::O_RDONLY {
            return Err(Errno::EROFS);
        }
        if !self.library.is_enabled() {
            return Err(Errno::EACCES);
        }
        let inode = self.index.lock().get(ino)?;
        let node = &inode.node;
        let file = node.file.as_ref().ok_or(Errno::EISDIR)?;
        let hash = node.hash.as_ref().ok_or(Errno::ENOENT)?;
        if !self.library.contains(hash) {
            return Err(Errno::ENOENT);
        }
        let handle = self.handle();
        let stream = Stream::new(hash.clone(), file.clone());
        self.files
            .lock()
            .insert(handle, Arc::new(Mutex::new(stream)));
        Ok(handle)
    }

    fn read_file(&self, fh: FileHandle, offset: u64, size: u32) -> Result<Vec<u8>, Errno> {
        let file = self.files.lock().get(&fh).cloned().ok_or(Errno::EBADF)?;
        let mut stream = file.lock();
        self.wait(stream.read(&self.library, offset, size))
    }
}

impl Filesystem for TorrentFs {
    fn init(&mut self, _: &Request, _: &mut fuser::KernelConfig) -> std::io::Result<()> {
        self.library.mounted.store(true, Ordering::Release);
        Ok(())
    }

    fn destroy(&self) {
        self.library.mounted.store(false, Ordering::Release);
    }

    fn lookup(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        match self.entry(parent, name) {
            Ok(inode) => reply.entry(&TTL, &inode.attr(), Generation(0)),
            Err(error) => reply.error(error),
        }
    }

    fn forget(&self, _: &Request, ino: INodeNo, nlookup: u64) {
        self.index.lock().forget(ino, nlookup);
        let mut recent = self.recent.lock();
        if recent.as_ref().is_some_and(|dir| dir.inode.id == ino) {
            *recent = None;
        }
    }

    fn getattr(&self, _: &Request, ino: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        match self.index.lock().get(ino) {
            Ok(inode) => reply.attr(&TTL, &inode.attr()),
            Err(error) => reply.error(error),
        }
    }

    fn opendir(&self, _: &Request, ino: INodeNo, _: OpenFlags, reply: ReplyOpen) {
        match self.directory(ino) {
            Ok(dir) => {
                let fh = self.handle();
                self.directories.lock().insert(fh, dir);
                reply.opened(fh, FopenFlags::empty());
            }
            Err(error) => reply.error(error),
        }
    }

    fn readdir(&self, _: &Request, _: INodeNo, fh: FileHandle, offset: u64, reply: ReplyDirectory) {
        let dir = self.directories.lock().get(&fh).cloned();
        match dir {
            Some(dir) if self.library.is_enabled() => dir.list(offset, reply),
            Some(_) => reply.error(Errno::EACCES),
            None => reply.error(Errno::EBADF),
        }
    }

    fn releasedir(&self, _: &Request, _: INodeNo, fh: FileHandle, _: OpenFlags, reply: ReplyEmpty) {
        self.directories.lock().remove(&fh);
        reply.ok();
    }

    fn open(&self, _: &Request, ino: INodeNo, flags: OpenFlags, _: bool, reply: ReplyOpen) {
        match self.open_file(ino, flags) {
            Ok(fh) => reply.opened(fh, FopenFlags::FOPEN_DIRECT_IO),
            Err(error) => reply.error(error),
        }
    }

    fn read(
        &self,
        _: &Request,
        _: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        match self.read_file(fh, offset, size) {
            Ok(data) => reply.data(&data),
            Err(error) => reply.error(error),
        }
    }

    fn release(
        &self,
        _: &Request,
        _: INodeNo,
        fh: FileHandle,
        _: OpenFlags,
        _: Option<LockOwner>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        self.files.lock().remove(&fh);
        reply.ok();
    }
}
