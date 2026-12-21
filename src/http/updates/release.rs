use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, Response, redirect::Policy};
use ring::digest::{self, SHA256};
use semver::Version;
use serde::Deserialize;
use tokio::io::AsyncWriteExt;

use crate::links::read_bounded;

const API: &str = "https://api.github.com/repos/Sheinices/CrabServer/releases?per_page=20";
const DOWNLOAD: &str = "https://github.com/Sheinices/CrabServer/releases/download";
const ARCHIVE_LIMIT: u64 = 128 * 1024 * 1024;

#[derive(Deserialize)]
struct Entry {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    state: String,
    size: u64,
    digest: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Release {
    pub version: Version,
    pub tag: String,
    pub name: String,
    pub size: u64,
    pub digest: [u8; 32],
    checksum_digest: [u8; 32],
}

fn checksum(asset: &Asset) -> Option<[u8; 32]> {
    let value = asset.digest.as_deref()?.strip_prefix("sha256:")?;
    let mut bytes = [0; 32];
    hex::decode_to_slice(value, &mut bytes).ok()?;
    Some(bytes)
}

fn stable_version(tag: &str) -> Option<Version> {
    let number = tag.strip_prefix('v').unwrap_or(tag);
    if number.len() > 40 || !number.bytes().all(|c| c.is_ascii_digit() || c == b'.') {
        return None;
    }
    Version::parse(number).ok()
}

pub(super) fn package() -> Option<&'static str> {
    let arch = match std::env::consts::ARCH {
        "arm" if cfg!(all(target_endian = "little", target_abi = "eabihf")) => "armhf",
        other => other,
    };
    package_for(std::env::consts::OS, arch)
}

fn package_for(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") => Some("CrabServer-macos-arm64.zip"),
        ("macos", "x86_64") => Some("CrabServer-macos-x86_64.zip"),
        ("windows", "x86_64") => Some("CrabServer-windows-amd64.zip"),
        ("windows", "x86") => Some("CrabServer-windows-386.zip"),
        ("linux", "x86_64") => Some("CrabServer-linux-amd64.tar.gz"),
        ("linux", "aarch64") => Some("CrabServer-linux-arm64.tar.gz"),
        ("linux", "armhf") => Some("CrabServer-linux-arm7.tar.gz"),
        _ => None,
    }
}

fn select(bytes: &[u8], package: &str, worker: bool) -> Result<Release> {
    let entries: Vec<Entry> = serde_json::from_slice(bytes)?;
    let mut names = vec![package.to_owned()];
    if worker && let Some((base, suffix)) = package.split_once('.') {
        names.insert(0, format!("{base}-gst.{suffix}"));
    }
    // A module-only release, a still-uploading tag or a late backport must
    // never displace a complete, newer package for this architecture.
    entries
        .into_iter()
        .filter_map(|entry| {
            if entry.draft || entry.prerelease {
                return None;
            }
            let version = stable_version(&entry.tag_name)?;
            let find = |name: &str| {
                entry
                    .assets
                    .iter()
                    .find(|asset| asset.name == name && asset.state == "uploaded")
            };
            names.iter().find_map(|name| {
                let archive = find(name)?;
                let sums = find(&format!("{name}.sha256"))?;
                if !(1..=ARCHIVE_LIMIT).contains(&archive.size) || !(1..=1024).contains(&sums.size)
                {
                    return None;
                }
                Some(Release {
                    version: version.clone(),
                    tag: entry.tag_name.clone(),
                    name: name.clone(),
                    size: archive.size,
                    digest: checksum(archive)?,
                    checksum_digest: checksum(sums)?,
                })
            })
        })
        .max_by(|a, b| a.version.cmp(&b.version))
        .context("no complete stable package for this platform")
}

fn client() -> Result<Client> {
    Ok(Client::builder()
        .user_agent(concat!("CrabServer/", env!("CARGO_PKG_VERSION")))
        .https_only(true)
        .no_proxy()
        .connect_timeout(Duration::from_secs(8))
        .read_timeout(Duration::from_secs(20))
        .redirect(Policy::custom(|attempt| {
            let url = attempt.url();
            let allowed = matches!(
                url.host_str(),
                Some("release-assets.githubusercontent.com" | "objects.githubusercontent.com")
            );
            if attempt.previous().len() <= 3
                && allowed
                && url.scheme() == "https"
                && url.port_or_known_default() == Some(443)
                && url.username().is_empty()
                && url.password().is_none()
            {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .build()?)
}

async fn get(client: &Client, url: &str, seconds: u64) -> Result<Response> {
    let response = client
        .get(url)
        .timeout(Duration::from_secs(seconds))
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    ensure!(
        response.status() == 200,
        "GitHub HTTP {}",
        response.status()
    );
    Ok(response)
}

pub(super) async fn latest(worker: bool) -> Result<Release> {
    let name = package().context("platform not supported")?;
    let response = get(&client()?, API, 20).await?;
    let bytes = read_bounded(response, 8 * 1024 * 1024).await?;
    select(&bytes, name, worker)
}

impl Release {
    pub fn url(&self) -> String {
        format!("{DOWNLOAD}/{}/{}", self.tag, self.name)
    }

    fn verify_checksums(&self, contents: &[u8]) -> Result<()> {
        ensure!(
            digest::digest(&SHA256, contents).as_ref() == self.checksum_digest,
            "unexpected checksum file digest"
        );
        let mut fields = std::str::from_utf8(contents)?.split_whitespace();
        let expected = hex::encode(self.digest);
        ensure!(
            fields.next() == Some(expected.as_str())
                && fields.next() == Some(self.name.as_str())
                && fields.next().is_none(),
            "checksum does not match the release"
        );
        Ok(())
    }

    pub async fn download(&self, path: &std::path::Path, progress: impl Fn(u64)) -> Result<()> {
        let client = client()?;
        let url = self.url();
        let sums = get(&client, &format!("{url}.sha256"), 20).await?;
        self.verify_checksums(&read_bounded(sums, 1024).await?)?;

        let mut response = get(&client, &url, 300).await?;
        if let Some(size) = response.content_length() {
            ensure!(size == self.size, "unexpected download length");
        }
        let mut file = tokio::fs::File::create_new(path).await?;
        let mut hash = digest::Context::new(&SHA256);
        let mut bytes = 0;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(reqwest::Error::without_url)?
        {
            bytes += chunk.len() as u64;
            if bytes > self.size {
                bail!("excess download data");
            }
            hash.update(&chunk);
            file.write_all(&chunk).await?;
            progress(bytes);
        }
        ensure!(
            bytes == self.size && hash.finish().as_ref() == self.digest,
            "archive SHA-256 or length mismatch"
        );
        file.flush().await?;
        file.sync_all().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const NAME: &str = "CrabServer-macos-arm64.zip";

    #[test]
    fn release_archives_match_the_running_binary() {
        for (os, arch, file) in [
            ("windows", "x86", "CrabServer-windows-386.zip"),
            ("windows", "x86_64", "CrabServer-windows-amd64.zip"),
            ("linux", "armhf", "CrabServer-linux-arm7.tar.gz"),
            ("linux", "aarch64", "CrabServer-linux-arm64.tar.gz"),
            ("linux", "x86_64", "CrabServer-linux-amd64.tar.gz"),
            ("macos", "aarch64", NAME),
            ("macos", "x86_64", "CrabServer-macos-x86_64.zip"),
        ] {
            assert_eq!(package_for(os, arch), Some(file));
        }
        assert_eq!(package_for("linux", "arm"), None);
        assert_eq!(package_for("linux", "x86"), None);
        assert_eq!(package_for("android", "x86"), None);
    }

    fn asset(name: &str, data: &[u8]) -> Value {
        json!({
            "name": name,
            "state": "uploaded",
            "size": data.len(),
            "digest": format!("sha256:{}", hex::encode(digest::digest(&SHA256, data))),
        })
    }

    fn package_assets(name: &str) -> (Vec<Value>, String) {
        let archive = asset(name, b"test zip");
        let hash = &archive["digest"].as_str().unwrap()[7..];
        let checksum = format!("{hash}  {name}\n");
        let sidecar = asset(&format!("{name}.sha256"), checksum.as_bytes());
        (vec![archive, sidecar], checksum)
    }

    fn entry(tag: &str) -> Value {
        json!({
            "tag_name": tag, "draft": false, "prerelease": false, "assets": package_assets(NAME).0
        })
    }

    fn select_test(entries: &[Value], worker: bool) -> Result<Release> {
        select(&serde_json::to_vec(entries)?, NAME, worker)
    }

    #[test]
    fn latest_is_numeric_stable_and_complete() {
        let mut draft = entry("v9.0.0");
        draft["draft"] = json!(true);
        let mut preview = entry("v8.0.0");
        preview["prerelease"] = json!(true);
        let mut uploading = entry("v7.0.0");
        uploading["assets"][1]["state"] = json!("new");
        let mut missing_checksum = entry("v6.0.0");
        missing_checksum["assets"].as_array_mut().unwrap().pop();
        let mut missing_digest = entry("v5.0.0");
        missing_digest["assets"][0]["digest"] = Value::Null;
        let mut too_large = entry("v4.0.0");
        too_large["assets"][0]["size"] = json!(ARCHIVE_LIMIT + 1);
        let releases = [
            draft,
            preview,
            uploading,
            missing_checksum,
            missing_digest,
            too_large,
            entry("v10.0.0/../other"),
            entry("v3.0.0-beta"),
            entry("3.0.0+build"),
            entry("v01.1.1"),
            entry("1.9.12"),
            entry("1.10.2"),
            entry("v1.3.0"),
        ];
        let choice = select_test(&releases, false).unwrap();
        assert_eq!(choice.version, Version::new(1, 10, 2));
        assert_eq!(choice.url(), format!("{DOWNLOAD}/1.10.2/{NAME}"));
        assert!(select_test(&releases[..10], false).is_err());
    }

    #[test]
    fn worker_variant_and_two_trusted_digests_are_required() {
        let mut release = entry("v1.2.3");
        let gst = "CrabServer-macos-arm64-gst.zip";
        let (assets, checksum) = package_assets(gst);
        release["assets"].as_array_mut().unwrap().extend(assets);
        let entries = [release];
        assert_eq!(select_test(&entries, false).unwrap().name, NAME);
        let choice = select_test(&entries, true).unwrap();
        assert_eq!(choice.name, gst);
        assert!(choice.verify_checksums(checksum.as_bytes()).is_ok());
        assert!(choice.verify_checksums(b"wrong checksum").is_err());
        let mut wrong = choice.clone();
        wrong.digest[0] ^= 1;
        assert!(wrong.verify_checksums(checksum.as_bytes()).is_err());
        wrong = choice;
        wrong.name = NAME.to_string();
        assert!(wrong.verify_checksums(checksum.as_bytes()).is_err());
    }
}
