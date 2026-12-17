//! Optional local, read-only view of the same files served over WebDAV.

use std::{path::PathBuf, sync::Arc};

use anyhow::Result;
use tokio_util::sync::CancellationToken;

use crate::library::Library;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod filesystem;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod index;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod stream;

pub(crate) struct Mount {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    session: fuser::BackgroundSession,
}

impl Mount {
    pub async fn attach(
        library: Arc<Library>,
        shutdown: CancellationToken,
    ) -> Result<Option<Self>> {
        let Some(path) = library.args.fuse.clone() else {
            return Ok(None);
        };
        let session =
            tokio::task::spawn_blocking(move || Self::start(library, path, shutdown)).await??;
        Ok(Some(session))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn start(_: Arc<Library>, _: PathBuf, _: CancellationToken) -> Result<Self> {
        anyhow::bail!("--fuse requires Linux or macOS")
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn start(library: Arc<Library>, path: PathBuf, shutdown: CancellationToken) -> Result<Self> {
        use anyhow::Context;
        use fuser::{Config, MountOption, SessionACL};

        prepare_directory(&path)?;
        let mut config = Config::default();
        config.acl = SessionACL::Owner;
        config.n_threads = Some(4);
        config.mount_options = vec![
            MountOption::FSName("CrabServer".into()),
            MountOption::RO,
            MountOption::NoExec,
            MountOption::NoDev,
            MountOption::NoSuid,
            MountOption::DefaultPermissions,
        ];
        let fs = filesystem::TorrentFs::new(library, shutdown);
        let session = fuser::spawn_mount(fs, &path, &config)
            .with_context(|| format!("mount read-only FUSE at {}", path.display()))?;
        tracing::info!(path = %path.display(), "Mounted CrabServer library");
        Ok(Self { session })
    }

    pub async fn close(self) -> Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        tokio::task::spawn_blocking(move || self.session.umount_and_join()).await??;
        Ok(())
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn prepare_directory(path: &std::path::Path) -> Result<()> {
    use anyhow::{Context, ensure};

    std::fs::create_dir_all(path)
        .with_context(|| format!("create FUSE mount point {}", path.display()))?;
    ensure!(
        path.symlink_metadata()?.is_dir() && path.read_dir()?.next().is_none(),
        "FUSE requires an empty directory, not a file or symlink: {}",
        path.display()
    );
    Ok(())
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;

    #[test]
    fn mounting_does_not_cover_existing_files_or_follow_symlinks() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("media");
        prepare_directory(&path)?;
        let alias = root.path().join("link");
        std::os::unix::fs::symlink(&path, &alias)?;
        assert!(prepare_directory(&alias).is_err());
        std::fs::write(path.join("keep"), b"local data")?;
        assert!(prepare_directory(&path).is_err());
        assert_eq!(std::fs::read(path.join("keep"))?, b"local data");
        Ok(())
    }
}
