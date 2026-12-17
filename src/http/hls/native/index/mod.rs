//! Build a VOD timeline from container metadata. Downloading the movie just
//! to locate random access points would defeat progressive playback.

mod matroska;
mod mp4;

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use reqwest::{Client, StatusCode};
use std::time::Duration;

use super::{Config, Container, Info};
use crate::{config::MIB, links::read_bounded};

const MAX_METADATA: u64 = 4 * MIB;
const MAX_ENTRIES: usize = 100_000;
const SECOND: u64 = 1_000_000_000;

struct Input<'a> {
    client: Client,
    url: &'a str,
    size: u64,
    prefix: Bytes,
}

impl Input<'_> {
    async fn read(&self, offset: u64, length: u64) -> Result<Bytes> {
        let end = offset
            .checked_add(length)
            .context("index offset overflow")?;
        ensure!(
            length > 0 && length <= MAX_METADATA && end <= self.size,
            "invalid index range"
        );
        if end <= self.prefix.len() as u64 {
            return Ok(self.prefix.slice(offset as usize..end as usize));
        }
        let response = self
            .client
            .get(self.url)
            .header("Range", format!("bytes={offset}-{}", end - 1))
            .send()
            .await?;
        if response.status() != StatusCode::PARTIAL_CONTENT {
            return Err(std::io::Error::other("index range unavailable").into());
        }
        let body = read_bounded(response, length as usize).await?;
        ensure!(body.len() as u64 == length, "truncated index");
        Ok(body)
    }
}

pub(super) async fn keyframes(url: &str, container: Container, size: u64) -> Result<Vec<u64>> {
    let extract = async {
        let mut input = Input {
            client: Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            url,
            size,
            prefix: Bytes::new(),
        };
        input.prefix = input.read(0, size.min(128 * 1024)).await?;
        match container {
            Container::Matroska => matroska::keyframes(&input).await,
            Container::Mp4 => mp4::keyframes(&input).await,
            Container::Avi => Ok(Vec::new()),
        }
    };
    // A slow peer must not permanently mark an indexed film as unindexed.
    // Propagate transport failures so the next request can retry discovery.
    match tokio::time::timeout(Duration::from_secs(20), extract).await? {
        Err(error) if !error.is::<reqwest::Error>() && !error.is::<std::io::Error>() => {
            tracing::debug!(%error, "no usable container index");
            Ok(Vec::new())
        }
        result => result,
    }
}

pub(super) fn timeline(info: &Info, config: &Config) -> Option<Vec<u64>> {
    // Keep a UHD playlist close to the source GOP size. A 6-second
    // target can otherwise combine several large GOPs into a single
    // request, delaying startup on a TV with a small network buffer.
    let video = info.video();
    let budget = if video.width > 1920 || video.height > 1080 {
        8 * MIB
    } else {
        32 * MIB
    };
    let mean_budget =
        u128::from(info.duration_ns) * u128::from(budget) / u128::from(info.file_size.max(1));
    let target = u128::from(u64::from(config.segment_seconds) * SECOND)
        .min(mean_budget)
        .max(u128::from(SECOND));
    group(
        &info.keyframes,
        info.duration_ns,
        target as u64,
        u64::from(config.segment_diff) * SECOND,
    )
}

fn group(times: &[u64], duration: u64, goal: u64, tolerance: u64) -> Option<Vec<u64>> {
    if *times.first()? > SECOND / 2 || times.len() > MAX_ENTRIES || duration == 0 {
        return None;
    }
    let mut bounds = vec![0];
    let mut last = 0;
    let mut previous = 0;
    for &time in times {
        if time <= previous || time >= duration || duration - time < SECOND / 4 {
            continue;
        }
        if time - last >= goal.saturating_sub(50_000_000) {
            // Always cut on keyframes. If repeatedly rounding up has put
            // the timeline a whole segment plus SegmentDiff behind, use
            // the last available sync point before this target instead.
            let expected = (bounds.len() as u64 - 1).saturating_mul(goal);
            let correct = tolerance > 0
                && last.saturating_sub(expected) >= goal.saturating_add(tolerance)
                && time - last > goal
                && previous >= last + SECOND / 4;
            if correct {
                last = previous;
                bounds.push(last);
            }
            if time - last >= goal.saturating_sub(50_000_000) {
                last = time;
                bounds.push(last);
            }
        }
        previous = time;
    }
    bounds.push(duration);
    if bounds.windows(2).any(|w| w[1] - w[0] > 20 * SECOND) {
        return None;
    }
    Some(bounds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlists_follow_keyframes_and_ignore_short_audio_padding() {
        let cues = [0, 3, 5, 7, 9, 12, 14].map(|s| s * SECOND);
        let end = 14 * SECOND + 21_000_000;
        assert_eq!(
            group(&cues, end, 6 * SECOND, 20 * SECOND),
            Some(vec![0, 7 * SECOND, end])
        );
        assert!(group(&[], end, SECOND, 0).is_none());
        assert!(group(&[0], 80 * SECOND, SECOND, 0).is_none());
        assert!(group(&[SECOND], end, SECOND, 0).is_none());
    }

    #[test]
    fn alignment_corrects_drift_only_on_real_keyframes() {
        let cues: Vec<_> = (0..=14).map(|n| n * 4 * SECOND).collect();
        let end = 56 * SECOND;
        let aligned = group(&cues, end, 6 * SECOND, 2 * SECOND).unwrap();
        let free = group(&cues, end, 6 * SECOND, 0).unwrap();
        assert_eq!(aligned[5], 36 * SECOND);
        assert_eq!(free[5], 40 * SECOND);
        assert!(aligned.iter().all(|time| cues.contains(time)));
    }
}
