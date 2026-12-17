//! Read-only subset of the bbolt v2 format (little endian).
//!
//! A backup may be far larger than the piece cache. Follow only the three
//! TorrServer buckets and hold at most one overflow page at a time. Never
//! replay a free list or modify the source file.

use std::{
    collections::HashSet,
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

use anyhow::{Context, Result, ensure};

use super::Bucket;
use crate::config::MAX_META;

const HEADER: usize = 16;
const ELEMENT: usize = 16;
const BRANCH: u16 = 1;
const LEAF: u16 = 2;

fn bytes<const N: usize>(data: &[u8], at: usize) -> Result<[u8; N]> {
    Ok(*data
        .get(at..)
        .and_then(|slice| slice.first_chunk())
        .context("truncated bbolt page")?)
}

fn u16_at(data: &[u8], at: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(bytes(data, at)?))
}

fn u32_at(data: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(bytes(data, at)?))
}

fn u64_at(data: &[u8], at: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(bytes(data, at)?))
}

struct Meta {
    transaction: u64,
    size: u64,
    root: u64,
    high_water: u64,
}

impl Meta {
    fn read(file: &mut File, offset: u64, length: u64) -> Result<Self> {
        file.seek(SeekFrom::Start(offset))?;
        let mut data = [0; 80];
        file.read_exact(&mut data)?;
        ensure!(
            u16_at(&data, 8)? == 4 && u32_at(&data, 16)? == 0xed0cdaed,
            "not a bbolt database"
        );
        ensure!(u32_at(&data, 20)? == 2, "unsupported bbolt version");
        let sum = data[16..72]
            .iter()
            .fold(0xcbf29ce484222325_u64, |sum, &byte| {
                (sum ^ u64::from(byte)).wrapping_mul(0x100000001b3)
            });
        ensure!(u64_at(&data, 72)? == sum, "invalid bbolt checksum");
        let size = u64::from(u32_at(&data, 24)?);
        ensure!(
            size.is_power_of_two() && (1024..=65536).contains(&size),
            "invalid bbolt page size"
        );
        ensure!(offset == 0 || offset == size, "misplaced bbolt header");
        let high_water = u64_at(&data, 56)?;
        ensure!(high_water <= length / size, "truncated bbolt file");
        Ok(Self {
            transaction: u64_at(&data, 64)?,
            size,
            root: u64_at(&data, 32)?,
            high_water,
        })
    }

    fn latest(file: &mut File) -> Result<Self> {
        // Either meta page may be incomplete after an interrupted commit.
        let length = file.metadata()?.len();
        let candidates = [0, 1024, 2048, 4096, 8192, 16384, 32768, 65536];
        candidates
            .into_iter()
            .filter_map(|offset| Self::read(file, offset, length).ok())
            .max_by_key(|meta| meta.transaction)
            .context("no valid bbolt v2 metadata in config.db")
    }
}

struct Cursor {
    meta: Meta,
    pending: Vec<(Option<Bucket>, u64)>,
    visited: HashSet<u64>,
}

impl Cursor {
    fn push(&mut self, bucket: Option<Bucket>, id: u64) -> Result<()> {
        ensure!(
            (2..self.meta.high_water).contains(&id),
            "bbolt page out of range"
        );
        ensure!(self.visited.len() < 1_000_000, "too many bbolt pages");
        ensure!(self.visited.insert(id), "duplicate bbolt page");
        self.pending.push((bucket, id));
        Ok(())
    }

    fn page(&self, file: &mut File, id: u64) -> Result<Vec<u8>> {
        file.seek(SeekFrom::Start(id * self.meta.size))?;
        let mut header = [0; HEADER];
        file.read_exact(&mut header)?;
        ensure!(u64_at(&header, 0)? == id, "bbolt page id mismatch");
        let pages = 1 + u64::from(u32_at(&header, 12)?);
        ensure!(
            pages <= self.meta.high_water - id,
            "invalid bbolt overflow count"
        );
        let length = usize::try_from(pages * self.meta.size)?;
        ensure!(length <= 2 * MAX_META, "bbolt value too large");
        let mut result = vec![0; length];
        result[..HEADER].copy_from_slice(&header);
        file.read_exact(&mut result[HEADER..])?;
        Ok(result)
    }

    fn visit(
        &mut self,
        data: &[u8],
        bucket: Option<Bucket>,
        row: &mut impl FnMut(Bucket, &str, &[u8]) -> Result<()>,
    ) -> Result<()> {
        let kind = u16_at(data, 8)?;
        ensure!(matches!(kind, BRANCH | LEAF), "unknown bbolt page type");
        let count = usize::from(u16_at(data, 10)?);
        let mut end = HEADER + count * ELEMENT;
        ensure!(end <= data.len(), "truncated bbolt index");
        for index in 0..count {
            let at = HEADER + index * ELEMENT;
            if kind == BRANCH {
                self.push(bucket, u64_at(data, at + 8)?)?;
                continue;
            }

            // Leaf offsets are relative to the element, not the page.
            let flags = u32_at(data, at)?;
            let pos = at
                .checked_add(u32_at(data, at + 4)? as usize)
                .context("invalid leaf offset")?;
            ensure!(pos >= end, "overlapping bbolt entries");
            let key_len = u32_at(data, at + 8)? as usize;
            let value_len = u32_at(data, at + 12)? as usize;
            let (key, tail) = data
                .get(pos..)
                .and_then(|tail| tail.split_at_checked(key_len))
                .context("truncated bbolt key")?;
            let value = tail.get(..value_len).context("truncated bbolt value")?;
            end = pos + key_len + value_len;
            match (bucket, flags) {
                (None, 1) => {
                    let child = match key {
                        b"Settings" => Bucket::Settings,
                        b"Torrents" => Bucket::Torrents,
                        b"Viewed" => Bucket::Viewed,
                        _ => continue,
                    };
                    let root = u64_at(value, 0)?;
                    if root == 0 {
                        let inline = value.get(16..).context("missing inline bucket")?;
                        ensure!(u16_at(inline, 8)? == LEAF, "invalid inline bucket");
                        self.visit(inline, Some(child), row)?;
                    } else {
                        self.push(Some(child), root)?;
                    }
                }
                (Some(bucket), 0) => row(bucket, std::str::from_utf8(key)?, value)?,
                _ => {}
            }
        }
        Ok(())
    }
}

pub(super) fn read(
    path: &Path,
    mut row: impl FnMut(Bucket, &str, &[u8]) -> Result<()>,
) -> Result<()> {
    let mut file = File::open(path)?;
    file.try_lock_shared()
        .context("stop TorrServer or import a consistent copy of config.db")?;
    let meta = Meta::latest(&mut file)?;
    let mut cursor = Cursor {
        meta,
        pending: Vec::new(),
        visited: HashSet::new(),
    };
    cursor.push(None, cursor.meta.root)?;
    while let Some((bucket, id)) = cursor.pending.pop() {
        let data = cursor.page(&mut file, id)?;
        cursor
            .visit(&data, bucket, &mut row)
            .with_context(|| format!("bbolt page {id}"))?;
    }
    Ok(())
}
