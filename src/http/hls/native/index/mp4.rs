use anyhow::{Context, Result, bail, ensure};

use super::{Input, MAX_ENTRIES, MAX_METADATA, SECOND};

fn u32_at(data: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        data.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn header(data: &[u8]) -> Option<([u8; 4], usize, u64)> {
    let kind = data.get(4..8)?.try_into().ok()?;
    match u32_at(data, 0)? {
        1 => {
            let size = u64::from_be_bytes(data.get(8..16)?.try_into().ok()?);
            (size >= 16).then_some((kind, 16, size))
        }
        size if size >= 8 => Some((kind, 8, u64::from(size))),
        _ => None,
    }
}

fn boxes(mut data: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    std::iter::from_fn(move || {
        let (kind, width, size) = header(data)?;
        let end = usize::try_from(size).ok()?;
        let contents = data.get(width..end)?;
        data = data.get(end..)?;
        Some((kind, contents))
    })
    .take(4096)
}

fn find(data: &[u8], kind: [u8; 4]) -> Option<&[u8]> {
    boxes(data)
        .find(|(tag, _)| *tag == kind)
        .map(|(_, item)| item)
}

fn entries(data: &[u8], width: usize) -> Option<&[u8]> {
    let count = u32_at(data, 4)? as usize;
    data.get(8..8usize.checked_add(count.checked_mul(width)?)?)
}

// MP4 stores timing as runs of (sample count, value). Advance once through
// each table and only materialize the timestamps of sync samples.
struct Runs<'a> {
    rows: std::slice::ChunksExact<'a, u8>,
    start: u64,
    end: u64,
    elapsed: u64,
    value: u64,
}

impl<'a> Runs<'a> {
    fn new(data: &'a [u8]) -> Option<Self> {
        Some(Self {
            rows: entries(data, 8)?.chunks_exact(8),
            start: 0,
            end: 0,
            elapsed: 0,
            value: 0,
        })
    }

    fn advance(&mut self, sample: u64) -> Option<()> {
        while sample >= self.end {
            let row = self.rows.next()?;
            let spent = (self.end - self.start).checked_mul(self.value)?;
            self.elapsed = self.elapsed.checked_add(spent)?;
            self.start = self.end;
            self.end = self.start.checked_add(u64::from(u32_at(row, 0)?))?;
            self.value = u64::from(u32_at(row, 4)?);
        }
        Some(())
    }
}

fn timestamps(stbl: &[u8], scale: u32) -> Option<Vec<u64>> {
    let sync = entries(find(stbl, *b"stss")?, 4)?;
    if scale == 0 || sync.len() / 4 > MAX_ENTRIES {
        return None;
    }
    let mut decoding = Runs::new(find(stbl, *b"stts")?)?;
    let mut offsets = match find(stbl, *b"ctts") {
        Some(data) => Some((Runs::new(data)?, data.first() == Some(&1))),
        None => None,
    };
    let mut times = Vec::new();
    let mut origin = None;
    for row in sync.chunks_exact(4) {
        let sample = u64::from(u32_at(row, 0)?.checked_sub(1)?);
        decoding.advance(sample)?;
        let inside = sample
            .checked_sub(decoding.start)?
            .checked_mul(decoding.value)?;
        let dts = i128::from(decoding.elapsed.checked_add(inside)?);
        let mut pts = dts;
        if let Some((table, signed)) = &mut offsets {
            table.advance(sample)?;
            pts += if *signed {
                i128::from(table.value as i32)
            } else {
                i128::from(table.value)
            };
        }
        let first = *origin.get_or_insert(pts);
        let ticks = u128::try_from(pts - first).ok()?;
        let ns = u64::try_from(ticks * u128::from(SECOND) / u128::from(scale)).ok()?;
        if times.last().is_some_and(|last| ns <= *last) {
            return None;
        }
        times.push(ns);
    }
    Some(times)
}

fn video_times(moov: &[u8]) -> Option<Vec<u64>> {
    for (kind, trak) in boxes(moov) {
        if kind != *b"trak" {
            continue;
        }
        let mdia = find(trak, *b"mdia")?;
        if find(mdia, *b"hdlr")?.get(8..12)? != b"vide" {
            continue;
        }
        let mdhd = find(mdia, *b"mdhd")?;
        let offset = if mdhd.first() == Some(&1) { 20 } else { 12 };
        let scale = u32_at(mdhd, offset)?;
        let stbl = find(find(mdia, *b"minf")?, *b"stbl")?;
        return timestamps(stbl, scale);
    }
    None
}

pub(super) async fn keyframes(input: &Input<'_>) -> Result<Vec<u64>> {
    let mut offset = 0;
    for _ in 0..32 {
        let remaining = input.size - offset;
        let prefix = input.read(offset, remaining.min(16)).await?;
        let (kind, width, length) = header(&prefix).context("invalid MP4 header")?;
        ensure!(length <= remaining, "box extends past end of file");
        if kind == *b"moov" {
            ensure!(length <= MAX_METADATA, "MP4 index too large");
            let body = input
                .read(offset + width as u64, length - width as u64)
                .await?;
            return video_times(&body).context("no sync sample index");
        }
        offset += length;
    }
    bail!("moov not found")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_lengths_use_zero_based_indices_across_duration_changes() {
        let table = [0u32, 2, 4, 10, 3, 25].map(u32::to_be_bytes).concat();
        let mut runs = Runs::new(&table).unwrap();
        runs.advance(3).unwrap();
        assert_eq!((runs.start, runs.value, runs.elapsed), (0, 10, 0));
        runs.advance(4).unwrap();
        assert_eq!((runs.start, runs.value, runs.elapsed), (4, 25, 40));
        assert!(runs.advance(7).is_none());
        assert!(Runs::new(&table[..12]).is_none());
    }
}
