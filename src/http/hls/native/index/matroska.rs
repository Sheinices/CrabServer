use anyhow::{Context, Result, ensure};
use bytes::Bytes;

use super::{Input, MAX_ENTRIES, MAX_METADATA};

const SEGMENT: u64 = 0x18538067;
const SEEK_HEAD: u64 = 0x114d9b74;
const INFO: u64 = 0x1549a966;
const TRACKS: u64 = 0x1654ae6b;
const CUES: u64 = 0x1c53bb6b;

fn unsigned(data: &[u8]) -> Option<u64> {
    if !(1..=8).contains(&data.len()) {
        return None;
    }
    Some(
        data.iter()
            .fold(0, |value, &byte| (value << 8) | u64::from(byte)),
    )
}

// The marker bit is part of an EBML ID but is removed from the size.
fn header(data: &[u8]) -> Option<(u64, usize, u64)> {
    let width = data.first()?.leading_zeros() as usize + 1;
    if width > 4 {
        return None;
    }
    let id = unsigned(data.get(..width)?)?;
    let count = data.get(width)?.leading_zeros() as usize + 1;
    if count > 8 {
        return None;
    }
    let size = unsigned(data.get(width..width + count)?)?;
    Some((id, width + count, size & ((1u64 << (7 * count)) - 1)))
}

fn elements(mut data: &[u8]) -> impl Iterator<Item = (u64, &[u8])> {
    std::iter::from_fn(move || {
        let (id, offset, size) = header(data)?;
        let end = offset.checked_add(usize::try_from(size).ok()?)?;
        let item = data.get(offset..end)?;
        data = data.get(end..)?;
        Some((id, item))
    })
    .take(MAX_ENTRIES + 1)
}

fn field(data: &[u8], id: u64) -> Option<&[u8]> {
    elements(data)
        .find(|(kind, _)| *kind == id)
        .map(|(_, item)| item)
}

fn number(data: &[u8], id: u64) -> Option<u64> {
    unsigned(field(data, id)?)
}

fn segment_offset(data: &[u8]) -> Option<usize> {
    let mut pos = 0usize;
    for _ in 0..64 {
        let (id, length, size) = header(data.get(pos..)?)?;
        pos = pos.checked_add(length)?;
        if id == SEGMENT {
            return Some(pos);
        }
        pos = pos.checked_add(usize::try_from(size).ok()?)?;
    }
    None
}

async fn get(input: &Input<'_>, base: usize, id: u64) -> Result<Bytes> {
    let data = &input.prefix[base..];
    if let Some(item) = field(data, id) {
        return Ok(input.prefix.slice_ref(item));
    }
    let table = field(data, SEEK_HEAD).context("missing Matroska SeekHead")?;
    let relative = elements(table)
        .filter(|(kind, _)| *kind == 0x4dbb)
        .find_map(|(_, item)| {
            if number(item, 0x53ab) == Some(id) {
                number(item, 0x53ac)
            } else {
                None
            }
        })
        .context("missing Matroska index position")?;
    let offset = (base as u64)
        .checked_add(relative)
        .context("invalid SeekPosition")?;
    let remaining = input
        .size
        .checked_sub(offset)
        .context("element beyond file")?;
    let first = input.read(offset, remaining.min(12)).await?;
    let (kind, width, size) = header(&first).context("invalid EBML header")?;
    ensure!(kind == id && size <= MAX_METADATA, "invalid Matroska index");
    input.read(offset + width as u64, size).await
}

fn video_track(tracks: &[u8]) -> Option<u64> {
    elements(tracks)
        .filter(|(kind, _)| *kind == 0xae)
        .find_map(|(_, item)| {
            if number(item, 0x83) == Some(1) {
                number(item, 0xd7)
            } else {
                None
            }
        })
}

fn parse(cues: &[u8], track: u64, scale: u64) -> Result<Vec<u64>> {
    let mut times = Vec::new();
    for (kind, point) in elements(cues) {
        if kind != 0xbb {
            continue;
        }
        let video = elements(point).any(|(id, positions)| {
            id == 0xb7
                && number(positions, 0xf7) == Some(track)
                && number(positions, 0xf1).is_some()
        });
        if video {
            let time = number(point, 0xb3)
                .and_then(|v| v.checked_mul(scale))
                .context("invalid CueTime")?;
            ensure!(times.len() < MAX_ENTRIES, "too many cue points");
            times.push(time);
        }
    }
    times.sort_unstable();
    times.dedup();
    Ok(times)
}

pub(super) async fn keyframes(input: &Input<'_>) -> Result<Vec<u64>> {
    let base = segment_offset(&input.prefix).context("no Matroska segment")?;
    let info = get(input, base, INFO).await?;
    let scale = number(&info, 0x2ad7b1).unwrap_or(1_000_000);
    let tracks = get(input, base, TRACKS).await?;
    let track = video_track(&tracks).context("missing video track number")?;
    let cues = get(input, base, CUES).await?;
    parse(&cues, track, scale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cue_points_only_include_the_requested_track() -> Result<()> {
        let point = [
            0xbb, 0x8b, 0xb3, 0x81, 3, 0xb7, 0x86, 0xf7, 0x81, 2, 0xf1, 0x81, 0,
        ];
        assert!(parse(&point, 1, 10)?.is_empty());
        assert_eq!(parse(&point, 2, 10)?, [30]);
        assert!(parse(&point, 2, u64::MAX).is_err());
        for len in 0..point.len() {
            assert!(parse(&point[..len], 2, 1)?.is_empty());
        }
        Ok(())
    }
}
