use std::{
    fs::File,
    io::{self, Read},
    path::Path,
};

use anyhow::{Result, ensure};

pub(super) const SERVER: &str = if cfg!(windows) {
    "CrabServer.exe"
} else {
    "CrabServer"
};
pub(super) const WORKER: &str = if cfg!(windows) {
    "crabserver-gst.exe"
} else {
    "crabserver-gst"
};

const FILE_LIMIT: u64 = 192 * 1024 * 1024;
const ENTRY_LIMIT: usize = 1024;

// Never use an archive path as a destination. Only these two root-level
// files can be installed. In particular, never unpack a data directory.
fn executable(name: &str, worker: bool) -> Option<&'static str> {
    match name {
        SERVER => Some(SERVER),
        WORKER if worker => Some(WORKER),
        _ => None,
    }
}

fn extract_file(mut reader: impl Read, size: u64, destination: &Path) -> Result<()> {
    ensure!((1..=FILE_LIMIT).contains(&size), "invalid executable size");
    let mut file = File::create_new(destination)?;
    let length = io::copy(&mut reader.by_ref().take(size + 1), &mut file)?;
    ensure!(length == size, "truncated executable");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o755))?;
    }
    file.sync_all()?;
    Ok(())
}

#[cfg(any(windows, target_os = "macos"))]
fn extract(archive: File, destination: &Path, worker: bool) -> Result<()> {
    let mut zip = zip::ZipArchive::new(archive)?;
    ensure!(zip.len() <= ENTRY_LIMIT, "too many ZIP entries");
    for index in 0..zip.len() {
        let entry = zip.by_index(index)?;
        if let Some(name) = executable(&entry.name()?, worker) {
            ensure!(entry.is_file() && !entry.is_symlink(), "invalid ZIP entry");
            let size = entry.size();
            extract_file(entry, size, &destination.join(name))?;
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn extract(archive: File, destination: &Path, worker: bool) -> Result<()> {
    let stream = flate2::read::GzDecoder::new(archive).take(2 * FILE_LIMIT);
    let mut tar = tar::Archive::new(stream);
    for (index, entry) in tar.entries()?.enumerate() {
        ensure!(index < ENTRY_LIMIT, "too many tar entries");
        let entry = entry?;
        let path = entry.path_bytes();
        let path = std::str::from_utf8(&path)?;
        if let Some(name) = executable(path.strip_prefix("./").unwrap_or(path), worker) {
            ensure!(entry.header().entry_type().is_file(), "invalid tar entry");
            let size = entry.size();
            extract_file(entry, size, &destination.join(name))?;
        }
    }
    Ok(())
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn extract(_: File, _: &Path, _: bool) -> Result<()> {
    anyhow::bail!("unsupported update platform")
}

pub(super) fn unpack(path: &Path, destination: &Path, worker: bool) -> Result<()> {
    extract(File::open(path)?, destination, worker)?;
    ensure!(destination.join(SERVER).is_file(), "missing server");
    ensure!(
        !worker || destination.join(WORKER).is_file(),
        "missing GStreamer worker"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_install_the_requested_executables_at_the_package_root() {
        assert_eq!(executable(SERVER, false), Some(SERVER));
        assert_eq!(executable(WORKER, false), None);
        assert_eq!(executable(WORKER, true), Some(WORKER));
        for name in [
            "data/accs.db",
            "crabserver.redb",
            "../CrabServer",
            "/CrabServer",
            "x\\CrabServer.exe",
        ] {
            assert_eq!(executable(name, true), None);
        }
    }

    #[test]
    fn invalid_sizes_and_duplicate_targets_are_rejected() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join(SERVER);
        assert!(extract_file(&b""[..], 0, &file).is_err());
        assert!(extract_file(&b"x"[..], FILE_LIMIT + 1, &file).is_err());
        extract_file(&b"ok"[..], 2, &file).unwrap();
        assert!(extract_file(&b"overwrite"[..], 9, &file).is_err());
        assert_eq!(std::fs::read(file).unwrap(), b"ok");
        assert!(extract_file(&b"longer"[..], 3, &root.path().join("extra")).is_err());
        assert!(extract_file(&b"short"[..], 6, &root.path().join("partial")).is_err());
    }
}
