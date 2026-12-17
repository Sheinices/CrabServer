//! Optional, per-torrent disk cache. The slot table is a hint, never a proof
//! that a piece was fully written or still belongs to the advertised index.

use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Seek, SeekFrom, Write},
    path::Path,
    sync::Arc,
    time::Instant,
};

use anyhow::{Context, Result, ensure};
use ring::digest::{self, SHA1_FOR_LEGACY_USE_ONLY};
use tokio_util::sync::CancellationToken;

use super::{Backing, Cache, Piece, PieceState, Slots};

const MAGIC: &[u8; 12] = b"CrabCache_v1";
const HEADER_SIZE: u64 = 40;
const ENTRY_SIZE: u64 = 4;
const VACANT: u32 = u32::MAX;

fn open_file(path: &Path) -> Result<(File, bool)> {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let (file, created) = match options.create_new(true).open(path) {
        Ok(file) => (file, true),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            let metadata = fs::symlink_metadata(path)?;
            ensure!(metadata.is_file(), "not a regular cache file");
            let file = options.create_new(false).open(path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let opened = file.metadata()?;
                ensure!(
                    opened.dev() == metadata.dev()
                        && opened.ino() == metadata.ino()
                        && opened.nlink() == 1,
                    "refusing to modify a linked cache file"
                );
            }
            (file, false)
        }
        Err(error) => return Err(error.into()),
    };
    file.try_lock().context("cannot lock disk cache")?;
    Ok((file, created))
}

fn slot_table(
    file: &mut File,
    created: bool,
    hash: &[u8; 20],
    capacity: u64,
    piece: u64,
) -> Result<Vec<u8>> {
    let mut header = [0; HEADER_SIZE as usize];
    header[..12].copy_from_slice(MAGIC);
    header[12..32].copy_from_slice(hash);
    header[32..].copy_from_slice(&capacity.to_le_bytes());
    let mut table = vec![0xff; usize::try_from(capacity.div_ceil(piece) * ENTRY_SIZE)?];
    if !created {
        let mut previous = [0; HEADER_SIZE as usize];
        file.read_exact(&mut previous)?;
        ensure!(
            previous[..32] == header[..32],
            "unrecognized disk cache file"
        );
        if header == previous {
            match file.read_exact(&mut table) {
                Ok(_) => return Ok(table),
                Err(error) if error.kind() == ErrorKind::UnexpectedEof => table.fill(0xff),
                Err(error) => return Err(error.into()),
            }
        }
        // A new capacity changes the position of the payload and the last
        // fractional slot. Only reset our own matching, exclusively locked file.
        file.set_len(0)?;
        file.rewind()?;
    }
    file.write_all(&header)?;
    file.write_all(&table)?;
    Ok(table)
}

fn valid_piece(
    file: &mut File,
    offset: u64,
    length: u64,
    expected: &[u8],
    buffer: &mut [u8],
    cancel: &CancellationToken,
) -> Result<bool> {
    file.seek(SeekFrom::Start(offset))?;
    let mut digest = digest::Context::new(&SHA1_FOR_LEGACY_USE_ONLY);
    let mut remaining = length;
    while remaining > 0 {
        ensure!(!cancel.is_cancelled(), "torrent closed");
        let count = remaining.min(buffer.len() as u64) as usize;
        match file.read_exact(&mut buffer[..count]) {
            Ok(()) => digest.update(&buffer[..count]),
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => return Ok(false),
            Err(error) => return Err(error.into()),
        }
        remaining -= count as u64;
    }
    Ok(digest.finish().as_ref() == expected)
}

impl Cache {
    pub(in crate::engine) fn persistent(
        directory: &Path,
        capacity: u64,
        piece_length: u64,
        total: u64,
        torrent: &[u8],
        cancel: &CancellationToken,
    ) -> Result<Arc<Self>> {
        ensure!(!cancel.is_cancelled(), "torrent closed");
        ensure!(
            capacity >= piece_length.min(total),
            "CacheSize is smaller than one piece"
        );
        let meta = librqbit::torrent_from_bytes(torrent)?;
        let name = format!("CrabServer-{}.cache", meta.info_hash.as_string());
        let (mut file, created) = open_file(&directory.join(name))?;
        let table = slot_table(
            &mut file,
            created,
            &meta.info_hash.0,
            capacity,
            piece_length,
        )?;
        let data_start = HEADER_SIZE + table.len() as u64;
        let mut buffer = vec![0; 64 * 1024];
        let mut cache = Self::new(capacity, piece_length, total, Some(file), None)?;
        let slots = Arc::get_mut(&mut cache).expect("new cache").slots.get_mut();
        let Some(Backing::Disk {
            file,
            data_start: base,
        }) = &mut slots.backing
        else {
            unreachable!("disk backing required")
        };
        *base = data_start;
        for (index, record) in table.chunks_exact(ENTRY_SIZE as usize).enumerate() {
            let start = index as u64 * piece_length;
            let full = start + piece_length <= capacity;
            if full {
                slots.next += piece_length;
            }
            let id = u32::from_le_bytes(record.try_into()?);
            if id != VACANT
                && u64::from(id) < total.div_ceil(piece_length)
                && let Some(expected) = meta.info.data.get_hash(id)
                && !slots.pieces.contains_key(&id)
            {
                let length = piece_length.min(total - u64::from(id) * piece_length);
                // A short final piece always uses the fractional slot when it fits.
                if (length > capacity % piece_length) == full
                    && valid_piece(
                        file,
                        data_start + start,
                        length,
                        expected,
                        &mut buffer,
                        cancel,
                    )?
                {
                    slots.pieces.insert(
                        id,
                        Piece {
                            state: PieceState {
                                id,
                                length,
                                size: length,
                                completed: true,
                                priority: 0,
                            },
                            start,
                            touched: Instant::now(),
                        },
                    );
                    slots.reserved += length;
                    continue;
                }
            }
            if full {
                slots.free.push(start);
            }
        }
        slots.free.reverse();
        Ok(cache)
    }
}

impl Slots {
    pub(super) fn save_disk_index(&mut self, piece_length: u64) -> Result<()> {
        let Some(Backing::Disk { file, data_start }) = &mut self.backing else {
            return Ok(());
        };
        if *data_start == 0 {
            return Ok(());
        }
        let mut table = vec![0xff; usize::try_from(*data_start - HEADER_SIZE)?];
        for piece in self.pieces.values().filter(|piece| piece.state.completed) {
            let offset = usize::try_from(piece.start / piece_length * ENTRY_SIZE)?;
            table[offset..offset + 4].copy_from_slice(&piece.state.id.to_le_bytes());
        }
        file.seek(SeekFrom::Start(HEADER_SIZE))?;
        file.write_all(&table)?;
        Ok(())
    }
}
