use fuser::Errno;
use std::sync::Arc;

use crate::{engine::Reader, library::Library, metainfo::File};

/// Each open file has its own sequential cursor. Seeks drop the previous cache
/// window before reserving another, even when only one reader slot is free.
pub(super) struct Stream {
    hash: String,
    file: File,
    cursor: Option<(u64, Reader)>,
}

impl Stream {
    pub fn new(hash: String, file: File) -> Self {
        Self {
            hash,
            file,
            cursor: None,
        }
    }

    async fn seek(&self, library: &Arc<Library>, offset: u64) -> Result<Reader, Errno> {
        let active = library
            .acquire(&self.hash)
            .await
            .map_err(|_| Errno::ENOENT)?;
        let live = library.start(&active).await.map_err(|_| Errno::EIO)?;
        active.prepare_reader(&live, None);
        live.reader(&self.file, offset, self.file.length - offset)
            .await
            .map_err(|_| Errno::EIO)
    }

    pub async fn read(
        &mut self,
        library: &Arc<Library>,
        offset: u64,
        size: u32,
    ) -> Result<Vec<u8>, Errno> {
        let previous = self.cursor.take();
        if offset >= self.file.length || size == 0 {
            return Ok(Vec::new());
        }
        let mut reader = match previous {
            Some((position, reader)) if position == offset => reader,
            stale => {
                drop(stale);
                self.seek(library, offset).await?
            }
        };
        let length = (self.file.length - offset)
            .min(u64::from(size))
            .min(1024 * 1024);
        let mut buffer = vec![0; length as usize];
        let mut filled = 0;
        while filled < buffer.len() {
            let count = reader
                .read(&mut buffer[filled..])
                .await
                .map_err(|_| Errno::EIO)?;
            if count == 0 {
                break;
            }
            filled += count;
        }
        buffer.truncate(filled);
        let end = offset + filled as u64;
        if end < self.file.length {
            self.cursor = Some((end, reader));
        }
        Ok(buffer)
    }
}
