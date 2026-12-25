use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use super::{File, Metadata, Record};

pub(crate) fn mime_name(name: &str) -> &'static str {
    let ext = name
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        "mkv" => "video/x-matroska",
        "mka" => "audio/x-matroska",
        "ts" | "m2ts" | "mts" => "video/mp2t",
        "avi" => "video/x-msvideo",
        "m4v" => "video/mp4",
        "m4a" => "audio/mp4",
        "flac" => "audio/flac",
        "ac3" => "audio/ac3",
        "dts" => "audio/vnd.dts",
        "vtt" => "text/vtt",
        "srt" => "application/x-subrip",
        _ => mime_guess::from_ext(&ext)
            .first_raw()
            .filter(|s| s.starts_with("video/") || s.starts_with("audio/"))
            .unwrap_or("application/octet-stream"),
    }
}

// Match release tokens, including underscores as separators. A year, resolution
// or codec number alone is not an episode number.
static SERIES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)(?:^|[^\p{L}0-9])(?:
            s[0-9]{1,2}(?:[\s._-]*e[0-9]{1,3})*
            | ep?[0-9]{1,3}
            | [0-9]{1,2}[xх][0-9]{1,3}
            | [0-9]{1,3}\s*[-–]\s*[0-9]{1,3}\s+(?:из|of)\s+[0-9]{1,3}
            | (?:seasons?|episodes?|сезон[аы]?|сери[ияй]|эпизод[ы]?)[\s._:№-]*[0-9]{1,3}
            | [0-9]{1,3}(?:-?й)?[\s._-]*(?:сезон[аы]?|сери[ияй]|эпизод[аы]?)
        )(?:$|[^\p{L}0-9])",
    )
    .unwrap()
});

// Without an explicit season or episode marker, require two different
// numbers in the same position, as in "Show - 01.mkv" and "Show - 02.mkv".
static NUMBERED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|[\s._(\[-])([0-9]{2,3})(?:$|[\s._)\]-])").unwrap());

fn numbered_video(name: &str) -> Option<(&str, &str)> {
    let (stem, _) = name.rsplit_once('.')?;
    if stem.len() == 1 && stem.as_bytes()[0].is_ascii_digit() {
        return Some(("", stem));
    }
    let number = NUMBERED.captures(stem)?.get(1)?;
    Some((&stem[..number.start()], number.as_str()))
}

static VIDEO_RELEASE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)(?:^|[^\p{L}0-9])(?:
            (?:480|720|1080|2160|4320)[pi] | 4k | blu-?ray
            | web-?(?:dl|rip) | (?:bd|dvd|hd)rip
        )(?:$|[^\p{L}0-9])",
    )
    .unwrap()
});

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaKind {
    Video,
    Series,
    Audio,
    Other,
}

impl MediaKind {
    fn from_files(files: &[File]) -> Self {
        let mut kind = Self::Other;
        let mut previous = None;
        for file in files {
            let name = file.basename();
            let mime = mime_name(name);
            if mime.starts_with("video/") {
                if SERIES.is_match(&file.path) {
                    return Self::Series;
                }
                if let Some((prefix, number)) = numbered_video(name) {
                    if let Some((last_prefix, last_number)) = previous
                        && prefix == last_prefix
                        && number != last_number
                    {
                        return Self::Series;
                    }
                    previous = Some((prefix, number));
                }
                kind = Self::Video;
            } else if kind == Self::Other && mime.starts_with("audio/") {
                kind = Self::Audio;
            }
        }
        kind
    }
}

impl Metadata {
    pub(crate) fn media_kind(&self) -> MediaKind {
        MediaKind::from_files(&self.files)
    }
}

impl Record {
    pub(crate) fn inferred_category(&self) -> &'static str {
        let names = [self.name.as_str(), self.labels.title.as_str()];
        match self.media_kind {
            Some(MediaKind::Audio) => "music",
            Some(MediaKind::Series) => "tv",
            _ if names.iter().any(|name| SERIES.is_match(name)) => "tv",
            Some(MediaKind::Video) => "movie",
            Some(MediaKind::Other) => "other",
            None => {
                // A magnet may have only a display name until metadata arrives.
                for name in names {
                    let mime = mime_name(name);
                    if mime.starts_with("audio/") {
                        return "music";
                    }
                    if mime.starts_with("video/") || VIDEO_RELEASE.is_match(name) {
                        return "movie";
                    }
                }
                ""
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magnet_names_are_provisional_until_files_arrive() {
        for (name, expected) in [
            ("Once Upon a Time S01 BDRip 1080p", "tv"),
            ("Peaky.Blinders.S01.BDRip-HEVC.1080p", "tv"),
            ("Рассвет (2-й сезон) [WEB-DL]", "tv"),
            ("Рассвет [01-12 из 12] WEB-DL", "tv"),
            ("Сериал_Сезон_03_Серии_01-12", "tv"),
            ("Series 2x03.mp4", "tv"),
            ("How.To.Rob.A.Bank.2026.2160p.WEB-DL.DV.HDR10.mkv", "movie"),
            ("Ray.Gunn.2026.NF.WEB-DL.1080p.DV.mp4", "movie"),
            ("2019 Клетка духа - Воплощение - [4K][1080p]", "movie"),
            ("News.2026.1080p.DD5.1.H.264", "movie"),
            ("The.Movie.2026.BDRip.x265.AAC5.1.mkv", "movie"),
            ("01 - Track.FLAC", "music"),
            ("Unknown", ""),
            ("", ""),
        ] {
            let mut record = Record::new("0".repeat(40));
            record.name = name.into();
            assert_eq!(record.inferred_category(), expected, "{name}");
        }
        let mut record = Record::new("0".repeat(40));
        record.labels.title = "Demo 1080p".into();
        assert_eq!(record.inferred_category(), "movie");
        record.media_kind = Some(MediaKind::Series);
        assert_eq!(record.inferred_category(), "tv");
        record.media_kind = Some(MediaKind::Audio);
        assert_eq!(record.inferred_category(), "music");
    }

    #[test]
    fn classifies_video_paths_albums_and_non_media() {
        fn classify(paths: &[&str]) -> MediaKind {
            let files: Vec<_> = paths
                .iter()
                .map(|path| File {
                    path: path.to_string(),
                    id: 1,
                    engine_index: 0,
                    offset: 0,
                    length: 10,
                })
                .collect();
            MediaKind::from_files(&files)
        }

        for path in [
            "Show.S02E03.mkv",
            "Show_s01_e02.MP4",
            "Сериал/Сезон 2/Начало.avi",
            "Архив/1 серия.mkv",
            "Show/Season 01/Pilot.m4v",
            "Show/Episode 8.webm",
            "Show/E02.mp4",
        ] {
            assert_eq!(classify(&[path]), MediaKind::Series, "{path}");
        }
        assert_eq!(classify(&["01.mkv", "02.mkv"]), MediaKind::Series);
        assert_eq!(
            classify(&["Show - 01 [1080p].mkv", "Show - 02 [1080p].mkv"]),
            MediaKind::Series
        );
        assert_eq!(
            classify(&["Movie.10.bit.mkv", "Movie.10.bit.trailer.mp4"]),
            MediaKind::Video
        );
        assert_eq!(
            classify(&["movie.mkv", "sample.mp4", "rus.ac3", "S01E02.srt"]),
            MediaKind::Video
        );
        assert_eq!(classify(&["film A.mkv", "film B.avi"]), MediaKind::Video);
        assert_eq!(
            classify(&["cover.jpg", "01.flac", "02.mp3", "booklet.pdf"]),
            MediaKind::Audio
        );
        assert_eq!(classify(&["README.txt", "book.pdf"]), MediaKind::Other);
    }
}
