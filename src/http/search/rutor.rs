//! Scan a TorrServer rutor.ls snapshot one row at a time. Only the best
//! matches are retained, so an idle server does not keep a catalog in RAM.

use std::{
    cell::Cell,
    fmt,
    fs::File,
    io::{self, BufRead, BufReader, Read},
    path::Path,
};

use anyhow::{Result, ensure};
use flate2::{Decompress, FlushDecompress, Status};
use serde::de::{Deserializer, SeqAccess, Visitor};

use super::{Hit, LIMIT};

const MAX_DECODED: u64 = 1024 * 1024 * 1024;
const MAX_RECORD: u64 = 256 * 1024;

// DeflateDecoder treats premature EOF as a normal end of input. An index
// replacement must also have a complete DEFLATE stream and no trailing data.
struct IndexReader<'a> {
    input: BufReader<File>,
    inflater: Decompress,
    record_start: &'a Cell<u64>,
    consumed: &'a Cell<u64>,
    finished: bool,
}

impl Read for IndexReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.finished || buf.is_empty() {
            return Ok(0);
        }
        loop {
            let input = self.input.fill_buf()?;
            let start = self.inflater.total_in();
            let before = self.inflater.total_out();
            let status = self
                .inflater
                .decompress(input, buf, FlushDecompress::None)?;
            let read = (self.inflater.total_in() - start) as usize;
            self.input.consume(read);
            let total = self.inflater.total_out();
            if total > MAX_DECODED || total - self.record_start.get() > MAX_RECORD {
                return Err(io::Error::other("catalog or record exceeds size limit"));
            }
            self.consumed.set(total);
            if status == Status::StreamEnd {
                if !self.input.fill_buf()?.is_empty() {
                    return Err(io::Error::other("extra bytes after compressed catalog"));
                }
                self.finished = true;
            }
            if total > before || self.finished {
                return Ok((total - before) as usize);
            }
            if read == 0 {
                return Err(io::Error::other("truncated compressed catalog"));
            }
        }
    }
}

fn normalize(text: &str) -> String {
    text.to_lowercase().replace('ё', "е")
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|v| !v.is_empty())
}

struct Search<'a> {
    terms: Vec<&'a str>,
    plain: String,
}

struct Scan<'a> {
    search: Option<Search<'a>>,
    record_start: &'a Cell<u64>,
    consumed: &'a Cell<u64>,
}

impl<'de> Visitor<'de> for Scan<'_> {
    type Value = (usize, Vec<Hit>);

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an array of torrent records")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Self::Value, A::Error> {
        let mut results: Vec<(usize, Hit)> = Vec::new();
        let mut records = 0;
        while let Some(hit) = sequence.next_element::<Hit>()? {
            self.record_start.set(self.consumed.get());
            if !hit.name.is_empty() || !hit.title.is_empty() {
                records += 1;
            }
            let Some(search) = &self.search else {
                continue;
            };
            let aliases = hit
                .names
                .as_ref()
                .map(|names| names.join(" "))
                .unwrap_or_default();
            let text = normalize(&format!(
                "{} {} {aliases} {} {}",
                hit.name, hit.title, hit.year, hit.imdbid
            ));
            if !search.terms.iter().all(|term| text.contains(term)) {
                continue;
            }
            let candidate = normalize(&format!("{} {}", hit.name, hit.year));
            let joined = words(&candidate).collect::<String>();
            let score = strsim::levenshtein(&search.plain, &joined);
            let position = results.partition_point(|(rank, entry)| {
                *rank < score || (*rank == score && entry.create_date >= hit.create_date)
            });
            if position < LIMIT {
                results.insert(position, (score, hit));
                results.truncate(LIMIT);
            }
        }
        Ok((records, results.into_iter().map(|(_, hit)| hit).collect()))
    }
}

fn scan(path: &Path, search: Option<Search<'_>>) -> Result<(usize, Vec<Hit>)> {
    let record_start = Cell::new(0);
    let consumed = Cell::new(0);
    let decoded = IndexReader {
        input: BufReader::new(File::open(path)?),
        inflater: Decompress::new(false),
        record_start: &record_start,
        consumed: &consumed,
        finished: false,
    };
    let mut json = serde_json::Deserializer::from_reader(BufReader::new(decoded));
    let results = json.deserialize_seq(Scan {
        search,
        record_start: &record_start,
        consumed: &consumed,
    })?;
    json.end()?;
    Ok(results)
}

pub(super) fn validate(path: &Path) -> Result<usize> {
    let (records, _) = scan(path, None)?;
    ensure!(records > 0, "empty RuTor catalog");
    Ok(records)
}

pub(super) fn search(path: &Path, query: &str) -> Result<Vec<Hit>> {
    let query = normalize(query);
    let terms: Vec<_> = words(&query).collect();
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let search = Search {
        plain: terms.concat(),
        terms,
    };
    Ok(scan(path, Some(search))?.1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::DeflateEncoder};
    use std::io::Write;

    #[test]
    fn rejects_empty_invalid_and_oversized_downloads() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rutor.ls");
        let oversized = format!(r#"[{{"Name":"{}"}}]"#, "a".repeat(MAX_RECORD as usize + 1));
        for data in ["[]", "[{}]", "null", r#"[{"Name":"bad"}]junk"#, &oversized] {
            let mut writer = DeflateEncoder::new(File::create(&path)?, Compression::fast());
            writer.write_all(data.as_bytes())?;
            writer.finish()?;
            assert!(validate(&path).is_err());
        }
        Ok(())
    }

    #[test]
    fn reads_legacy_snapshot_without_loading_the_whole_index() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rutor.ls");
        let mut file = DeflateEncoder::new(File::create(&path)?, Compression::fast());
        file.write_all(
            r#"[{"Name":"Другой фильм"},{"Name":"Полёт","Names":["Flight"],"Year":2026,"Seed":7}]"#
                .as_bytes(),
        )?;
        file.finish()?;
        assert_eq!(validate(&path)?, 2);
        assert_eq!(search(&path, "полет 2026")?[0].seed, 7);
        assert_eq!(search(&path, "flight")?[0].name, "Полёт");
        Ok(())
    }
}
