//! mp4mux can emit one fragment per keyframe and per track. Seek through
//! the generated file, touching only its small headers. Each track keeps
//! its own decode timescale and the spacing between successive fragments.

use super::{Part, boxes, find};
use anyhow::{Context, Result, ensure};
use axum::body::Bytes;
use std::io::{Read, Seek, SeekFrom, Write};
use tempfile::NamedTempFile;

const MAX_HEADER: usize = 512 * 1024;

#[derive(Default)]
struct Track {
    id: u32,
    timescale: u32,
    initial: Option<u64>,
    composition_offset: u64,
}

fn read_u32(data: &[u8], offset: usize) -> Result<u32> {
    let field = data
        .get(offset..offset + 4)
        .context("truncated MP4 header")?;
    Ok(u32::from_be_bytes(field.try_into()?))
}

fn after_dates(data: &[u8]) -> Result<u32> {
    match data.first() {
        Some(0) => read_u32(data, 12),
        Some(1) => read_u32(data, 20),
        _ => anyhow::bail!("unsupported track header"),
    }
}

fn tracks(init: &[u8]) -> Result<Vec<Track>> {
    let moov = &init[find(init, *b"moov").context("missing moov")?];
    let mut tracks = Vec::new();
    for (tag, range) in boxes(moov) {
        if tag != *b"trak" {
            continue;
        }
        let trak = &moov[range];
        let tkhd = &trak[find(trak, *b"tkhd").context("missing tkhd")?];
        let mdia = &trak[find(trak, *b"mdia").context("missing mdia")?];
        let mdhd = &mdia[find(mdia, *b"mdhd").context("missing mdhd")?];
        let timescale = after_dates(mdhd)?;
        let id = after_dates(tkhd)?;
        ensure!(id > 0 && timescale > 0, "invalid MP4 track");
        tracks.push(Track {
            id,
            timescale,
            ..Default::default()
        });
        ensure!(tracks.len() <= 2, "too many tracks");
    }
    ensure!(!tracks.is_empty(), "missing media tracks");
    Ok(tracks)
}

// Decode timestamps differ from presentation timestamps when the source
// has B frames. In open GOPs that difference can change across boundaries.
fn first_composition_offset(trun: &[u8]) -> Result<u64> {
    let flags = read_u32(trun, 0)?;
    if flags & 0x800 == 0 {
        return Ok(0);
    }
    ensure!(read_u32(trun, 4)? > 0, "missing first sample");
    // Optional data offset, first sample flags, duration, size, flags.
    let preceding = (flags & 0x705).count_ones() as usize;
    Ok(u64::from(read_u32(trun, 8 + 4 * preceding)?))
}

fn adjust(moof: &mut [u8], tracks: &mut [Track], seq: u32, start_ns: u64) -> Result<()> {
    let header = find(moof, *b"mfhd").context("missing mfhd")?;
    moof[header]
        .get_mut(4..8)
        .context("truncated mfhd")?
        .copy_from_slice(&seq.to_be_bytes());
    let fragments: Vec<_> = boxes(moof)
        .filter_map(|(tag, range)| (tag == *b"traf").then_some(range))
        .collect();
    ensure!((1..=2).contains(&fragments.len()), "invalid track count");
    for fragment in fragments {
        let traf = &mut moof[fragment];
        let tfhd = find(traf, *b"tfhd").context("missing tfhd")?;
        let tfdt = find(traf, *b"tfdt").context("missing tfdt")?;
        let flags = &mut traf[tfhd];
        let id = read_u32(flags, 4)?;
        ensure!(flags[3] & 1 == 0, "absolute MP4 data offset");
        // trun offsets emitted by mp4mux are relative to the containing moof.
        flags[1] |= 0x02;
        let track = tracks
            .iter_mut()
            .find(|t| t.id == id)
            .context("unknown MP4 track")?;
        if track.initial.is_none() {
            let trun = find(traf, *b"trun").context("missing sample table")?;
            track.composition_offset = first_composition_offset(&traf[trun])?;
        }
        let field = &mut traf[tfdt];
        let value = match (field.first(), field.len()) {
            (Some(0), 8) => u64::from(read_u32(field, 4)?),
            (Some(1), 12) => u64::from_be_bytes(field[4..].try_into()?),
            _ => anyhow::bail!("invalid tfdt"),
        };
        let first = *track.initial.get_or_insert(value);
        let elapsed = value
            .checked_sub(first)
            .context("nonmonotonic fragment time")?;
        let start =
            (u128::from(start_ns) * u128::from(track.timescale) + 500_000_000) / 1_000_000_000;
        let next = u64::try_from(start)?
            .checked_sub(track.composition_offset)
            .context("invalid presentation offset")?
            .checked_add(elapsed)
            .context("timestamp overflow")?;
        if field.len() == 8 {
            field[4..].copy_from_slice(&u32::try_from(next)?.to_be_bytes());
        } else {
            field[4..].copy_from_slice(&next.to_be_bytes());
        }
    }
    Ok(())
}

impl Part {
    pub(in crate::http::hls) fn gstreamer(
        mut file: NamedTempFile,
        number: u32,
        start_ns: u64,
    ) -> Result<Self> {
        let size = file.as_file().metadata()?.len();
        ensure!(
            (32..=64 * 1024 * 1024).contains(&size),
            "unexpected segment size"
        );
        let mut init = Vec::new();
        let mut media = Vec::new();
        let mut pos = 0;
        let mut count = 0;
        let mut payload = false;
        while pos < size {
            file.seek(SeekFrom::Start(pos))?;
            let mut prefix = [0; 8];
            file.read_exact(&mut prefix)?;
            let length = u64::from(read_u32(&prefix, 0)?);
            ensure!((8..=size - pos).contains(&length), "truncated MP4 box");
            match &prefix[4..] {
                b"moof" => {
                    ensure!(!payload && count < 255, "too many or incomplete fragments");
                    if count == 0 {
                        ensure!(
                            (8..=MAX_HEADER as u64).contains(&pos),
                            "invalid init length"
                        );
                        init.resize(pos as usize, 0);
                        file.rewind()?;
                        file.read_exact(&mut init)?;
                        media = tracks(&init)?;
                        file.seek(SeekFrom::Start(pos + 8))?;
                    }
                    ensure!(length <= MAX_HEADER as u64, "fragment header too large");
                    let mut moof = vec![0; length as usize - 8];
                    file.read_exact(&mut moof)?;
                    count += 1;
                    adjust(&mut moof, &mut media, number * 256 + count, start_ns)?;
                    file.seek(SeekFrom::Start(pos + 8))?;
                    file.write_all(&moof)?;
                    payload = true;
                }
                b"mdat" => {
                    ensure!(payload && length > 8, "missing media fragment");
                    payload = false;
                }
                _ => ensure!(count == 0, "unexpected trailing MP4 box"),
            }
            pos += length;
        }
        ensure!(count > 0 && !payload, "incomplete GStreamer fragment");
        ensure!(
            media.iter().all(|t| t.initial.is_some()),
            "empty output track"
        );
        Ok(Self {
            number,
            size: size - init.len() as u64,
            init: Bytes::from(init),
            file,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_empty_or_oversized_generated_boxes() -> Result<()> {
        for size in [0u32, 4, u32::MAX] {
            let mut file = NamedTempFile::new()?;
            file.write_all(&size.to_be_bytes())?;
            file.write_all(b"moof")?;
            file.write_all(&[0; 64])?;
            assert!(Part::gstreamer(file, 0, 0).is_err());
        }
        Ok(())
    }

    #[test]
    fn presentation_offsets_follow_the_optional_sample_fields() -> Result<()> {
        let trun = [0x0f01u32, 1, 200, 100, 403, 64, 240]
            .map(u32::to_be_bytes)
            .concat();
        assert_eq!(first_composition_offset(&trun)?, 240);
        assert!(first_composition_offset(&trun[..27]).is_err());
        assert_eq!(first_composition_offset(&0x701u32.to_be_bytes())?, 0);
        Ok(())
    }
}
