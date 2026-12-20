use std::{
    env, fs,
    io::{IsTerminal, Read},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use ring::digest::{self, SHA256};
use tempfile::TempDir;

use super::{
    archive::{self, SERVER, WORKER},
    release::Release,
};

const READY: &str = "CRABSERVER_RESTART_MARKER";
const RECOVERED: &str = "CRABSERVER_RESTORED_VERSION";

#[derive(Clone)]
pub(super) struct Target {
    path: PathBuf,
    pub worker: bool,
    check_worker: bool,
}

impl Target {
    pub fn current(gst: bool, external_worker: bool) -> Option<Self> {
        let path = env::current_exe().ok()?;
        if path.file_name()?.to_str()? != SERVER || !path.is_file() {
            return None;
        }
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::{Access, access};

            // A standalone update needs to stage files and rename them here.
            access(path.parent()?, Access::WRITE_OK | Access::EXEC_OK).ok()?;
        }
        let worker = path.with_file_name(WORKER).is_file();
        let check_worker = gst && !external_worker;
        if check_worker && !worker {
            return None;
        }
        Some(Self {
            path,
            worker,
            check_worker,
        })
    }

    pub async fn prepare(&self, release: Release, progress: impl Fn(u64)) -> Result<Prepared> {
        let parent = self.path.parent().context("no installation directory")?;
        let mut builder = tempfile::Builder::new();
        builder.prefix(".crabserver-update-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let staging = builder
            .tempdir_in(parent)
            .context("installation directory is not writable")?;
        let archive = staging.path().join("download");
        release.download(&archive, progress).await?;
        let target = self.clone();
        let prepared = tokio::task::spawn_blocking(move || {
            archive::unpack(&archive, staging.path(), target.worker)?;
            fs::remove_file(archive)?;
            Prepared::stage(staging, target)
        })
        .await??;

        let version = probe(&prepared.dir.path().join(SERVER), "--version").await?;
        ensure!(
            version.trim() == format!("CrabServer {}", release.version),
            "executable version differs from the release tag"
        );
        if self.check_worker {
            probe(&prepared.dir.path().join(WORKER), "--check").await?;
        }
        Ok(prepared)
    }
}

async fn probe(executable: &Path, argument: &str) -> Result<String> {
    let command = tokio::process::Command::new(executable)
        .arg(argument)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let output = tokio::time::timeout(Duration::from_secs(20), command).await??;
    ensure!(output.status.success(), "preflight failed for {argument}");
    Ok(String::from_utf8(output.stdout)?)
}

fn fingerprint(path: &Path) -> Result<digest::Digest> {
    ensure!(
        path.symlink_metadata()?.is_file(),
        "expected a regular file"
    );
    let mut context = digest::Context::new(&SHA256);
    let mut file = fs::File::open(path)?;
    let mut buffer = [0; 64 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            return Ok(context.finish());
        }
        context.update(&buffer[..n]);
    }
}

struct Replacement {
    current: PathBuf,
    candidate: PathBuf,
    backup: PathBuf,
    original: digest::Digest,
    verified: digest::Digest,
}

impl Replacement {
    fn stage(target: &Target, dir: &Path, name: &str) -> Result<Self> {
        let current = target.path.with_file_name(name);
        let candidate = dir.join(name);
        let backup = dir.join(format!("{name}.previous"));
        let original = fingerprint(&current)?;
        let verified = fingerprint(&candidate)?;
        fs::copy(&current, &backup)?;
        ensure!(
            fingerprint(&backup)?.as_ref() == original.as_ref(),
            "backup failed"
        );
        Ok(Self {
            current,
            candidate,
            backup,
            original,
            verified,
        })
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            fingerprint(&self.current)?.as_ref() == self.original.as_ref(),
            "installation changed while waiting"
        );
        ensure!(
            fingerprint(&self.candidate)?.as_ref() == self.verified.as_ref(),
            "staged file changed while waiting"
        );
        ensure!(
            fingerprint(&self.backup)?.as_ref() == self.original.as_ref(),
            "backup changed while waiting"
        );
        Ok(())
    }

    fn replace(&self) -> Result<()> {
        #[cfg(windows)]
        if self.current.file_name() == Some(SERVER.as_ref()) {
            ensure!(env::current_exe()? == self.current, "executable moved");
            self_replace::self_replace(&self.candidate)?;
            return Ok(());
        }
        fs::rename(&self.candidate, &self.current)?;
        Ok(())
    }

    fn restore(&self) -> Result<()> {
        if let Ok(current) = fingerprint(&self.current)
            && current.as_ref() == self.original.as_ref()
        {
            return Ok(());
        }
        ensure!(
            fingerprint(&self.backup)?.as_ref() == self.original.as_ref(),
            "backup integrity check failed"
        );
        fs::rename(&self.backup, &self.current)?;
        Ok(())
    }
}

/// The owner keeps the verified staging directory alive across HTTP shutdown.
pub struct Prepared {
    dir: TempDir,
    executable: PathBuf,
    files: Vec<Replacement>,
}

impl Prepared {
    fn stage(dir: TempDir, target: Target) -> Result<Self> {
        let mut files = Vec::new();
        if target.worker {
            files.push(Replacement::stage(&target, dir.path(), WORKER)?);
        }
        files.push(Replacement::stage(&target, dir.path(), SERVER)?);
        Ok(Self {
            dir,
            executable: target.path,
            files,
        })
    }

    pub(super) fn validate(&self) -> Result<()> {
        for file in &self.files {
            file.validate()?;
        }
        Ok(())
    }

    fn switch<T>(&self, attempted: &mut usize, launch: impl FnOnce() -> Result<T>) -> Result<T> {
        self.validate()?;
        for (index, file) in self.files.iter().enumerate() {
            // A Windows executable can be moved out of the way before the
            // final rename fails. Include that operation in the rollback.
            *attempted = index + 1;
            file.replace()?;
        }
        launch()
    }

    fn restore(&self, attempted: usize) -> Result<()> {
        let mut errors = Vec::new();
        for file in self.files[..attempted].iter().rev() {
            if let Err(error) = file.restore() {
                errors.push(error.to_string());
            }
        }
        ensure!(errors.is_empty(), "restore failed: {}", errors.join(", "));
        Ok(())
    }

    /// Called only by the standalone process, after dropping the Tokio runtime
    /// and releasing the HTTP listeners and the redb file lock.
    pub fn restart(self) -> Result<()> {
        let marker = self.dir.path().join("ready");
        let mut attempted = 0;
        let result = self.switch(&mut attempted, || launch(&self.executable, &marker, false));
        let mut child = match result {
            Ok(child) => child,
            Err(error) => {
                eprintln!("CrabServer update failed: {error:#}");
                if let Err(restore) = self.restore(attempted) {
                    let saved = self.dir.keep();
                    bail!("{restore:#}. Recovery files: {}", saved.display());
                }
                let server = self.files.last().context("missing server backup")?;
                ensure!(
                    fingerprint(&self.executable)?.as_ref() == server.original.as_ref(),
                    "the installed executable changed outside CrabServer"
                );
                launch(&self.executable, &marker, true)
                    .context("failed to restart previous version")?
            }
        };
        drop(self);
        // A terminal launched from Finder may close and hang up its children
        // when the foreground process exits.
        if std::io::stdout().is_terminal() {
            child.wait()?;
        }
        Ok(())
    }
}

fn launch(executable: &Path, marker: &Path, recovered: bool) -> Result<Child> {
    if marker.exists() {
        fs::remove_file(marker)?;
    }
    let mut child = Command::new(executable)
        .args(env::args_os().skip(1))
        .env(READY, marker)
        .env(RECOVERED, if recovered { "1" } else { "0" })
        .spawn()?;
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            bail!("server exited during startup: {status}");
        }
        if marker.is_file() {
            return Ok(child);
        }
        if start.elapsed() >= Duration::from_secs(45) {
            child.kill()?;
            child.wait()?;
            bail!("server did not confirm startup");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A successful bind of every listener is the handoff point. Never overwrite
/// any pre-existing file, even if the caller supplied the environment variable.
pub fn confirm_restart() -> Result<bool> {
    let Some(path) = env::var_os(READY).map(PathBuf::from) else {
        return Ok(false);
    };
    ensure!(
        path.file_name() == Some("ready".as_ref())
            && path
                .parent()
                .and_then(Path::file_name)
                .and_then(|v| v.to_str())
                .is_some_and(|v| v.starts_with(".crabserver-update-")),
        "invalid restart marker"
    );
    fs::File::create_new(path)?;
    Ok(true)
}

pub(super) fn recovered() -> bool {
    env::var_os(RECOVERED).as_deref() == Some("1".as_ref())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn prepared(parent: &Path) -> Prepared {
        let dir = tempfile::tempdir_in(parent).unwrap();
        for name in [SERVER, WORKER] {
            fs::write(parent.join(name), format!("previous-{name}")).unwrap();
            fs::write(dir.path().join(name), format!("new-{name}")).unwrap();
        }
        let target = Target {
            path: parent.join(SERVER),
            worker: true,
            check_worker: false,
        };
        Prepared::stage(dir, target).unwrap()
    }

    #[test]
    fn failed_launch_restores_both_executables_and_keeps_user_files() {
        let parent = tempfile::tempdir().unwrap();
        let path = parent.path();
        let update = prepared(path);
        fs::write(path.join("accs.db"), b"untouched").unwrap();
        let mut attempted = 0;
        let failed: Result<()> = update.switch(&mut attempted, || {
            for name in [SERVER, WORKER] {
                assert_eq!(fs::read_to_string(path.join(name))?, format!("new-{name}"));
            }
            bail!("simulated startup failure")
        });
        assert!(failed.is_err());
        update.restore(attempted).unwrap();
        for name in [SERVER, WORKER] {
            assert_eq!(
                fs::read_to_string(path.join(name)).unwrap(),
                format!("previous-{name}")
            );
        }
        assert_eq!(fs::read(path.join("accs.db")).unwrap(), b"untouched");
    }

    #[test]
    fn changes_while_waiting_cannot_be_applied_or_overwritten() {
        let parent = tempfile::tempdir().unwrap();
        let path = parent.path();
        let update = prepared(path);
        fs::write(update.dir.path().join(WORKER), b"damaged").unwrap();
        assert!(update.validate().is_err());
        let update = prepared(path);
        fs::write(path.join(SERVER), b"manually replaced").unwrap();
        let mut attempted = 0;
        assert!(update.switch(&mut attempted, || Ok(())).is_err());
        assert_eq!(attempted, 0);
        update.restore(attempted).unwrap();
        assert_eq!(fs::read(path.join(SERVER)).unwrap(), b"manually replaced");
    }
}
