//! Linux services delegate replacement to the installer on the host. The
//! connection belongs to this update only. Closing it before commit cancels.
use std::{
    env, fs,
    os::unix::fs::FileTypeExt,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Result, bail, ensure};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    time::timeout,
};

use super::release::Release;

#[derive(Clone, Copy)]
pub(super) enum Service {
    Systemd,
    Docker,
}

impl Service {
    pub fn current() -> Option<Self> {
        if !cfg!(target_os = "linux") {
            return None;
        }
        let exe = env::current_exe().ok()?;
        if env::var_os("INVOCATION_ID").is_some() && exe == Path::new("/opt/crabserver/CrabServer")
        {
            Some(Self::Systemd)
        } else if std::process::id() == 1 && exe == Path::new("/usr/local/bin/CrabServer") {
            Some(Self::Docker)
        } else {
            None
        }
    }

    fn directory(self) -> &'static Path {
        match self {
            Self::Systemd => Path::new("/run/crabserver-update-systemd"),
            Self::Docker => Path::new("/run/crabserver-update-docker"),
        }
    }

    fn socket(self) -> PathBuf {
        self.directory().join("control.sock")
    }

    pub fn available(self) -> bool {
        self.socket()
            .symlink_metadata()
            .is_ok_and(|info| info.file_type().is_socket())
    }

    pub fn recovered(self) -> bool {
        fs::read_to_string(self.directory().join("restored"))
            .is_ok_and(|version| version == env!("CARGO_PKG_VERSION"))
    }

    pub async fn prepare(self, release: &Release, progress: impl Fn(u64)) -> Result<UnixStream> {
        let socket = UnixStream::connect(self.socket()).await?;
        // The helper independently resolves this tag, architecture and digest
        // on GitHub. No URLs, filenames, service names or commands cross over.
        let request = format!("{} {}\n", release.tag, hex::encode(release.digest));
        timeout(
            Duration::from_secs(15 * 60),
            stage(socket, &request, release.size, progress),
        )
        .await?
    }
}

async fn stage(
    mut socket: UnixStream,
    request: &str,
    size: u64,
    mut progress: impl FnMut(u64),
) -> Result<UnixStream> {
    socket.write_all(request.as_bytes()).await?;
    let mut reader = BufReader::new(socket);
    let mut received = 0;
    loop {
        let mut line = String::new();
        (&mut reader).take(32).read_line(&mut line).await?;
        if line == "ready\n" {
            ensure!(received == size, "incomplete update");
            return Ok(reader.into_inner());
        }
        let Some(value) = line.strip_suffix('\n') else {
            bail!("update helper disconnected");
        };
        let bytes = value.parse::<u64>()?;
        ensure!(bytes > received && bytes <= size, "bad download progress");
        received = bytes;
        progress(bytes);
    }
}

pub(super) async fn commit(mut socket: UnixStream) -> Result<()> {
    socket.write_all(b"install\n").await?;
    // The host stops this process through systemd or Compose. If the helper
    // fails before that, leave the current server running and release playback.
    timeout(Duration::from_secs(60), socket.read_u8()).await??;
    bail!("update helper did not restart the service")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancellation_closes_the_socket_without_authorizing_installation() -> Result<()> {
        let (client, mut host) = UnixStream::pair()?;
        host.write_all(b"4\n10\nready\n").await?;
        let mut received = Vec::new();
        let staged = stage(client, "tag digest\n", 10, |n| received.push(n)).await?;
        assert_eq!(received, [4, 10]);
        drop(staged);
        let mut input = String::new();
        host.read_to_string(&mut input).await?;
        assert_eq!(input, "tag digest\n");
        Ok(())
    }

    #[tokio::test]
    async fn disconnect_after_commit_is_a_failure_while_still_running() -> Result<()> {
        let (client, mut host) = UnixStream::pair()?;
        let helper = async move {
            let mut input = [0; 8];
            host.read_exact(&mut input).await.unwrap();
            assert_eq!(&input, b"install\n");
        };
        let (result, ()) = tokio::join!(commit(client), helper);
        assert!(result.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn only_complete_monotonic_progress_can_reach_ready() -> Result<()> {
        for invalid in [
            "ready\n",
            "10\n",
            "10\nready",
            "11\nready\n",
            "3\n2\n10\nready\n",
            "10\nother\n",
            "1234567890123456789012345678901234",
        ] {
            let (client, mut host) = UnixStream::pair()?;
            host.write_all(invalid.as_bytes()).await?;
            host.shutdown().await?;
            assert!(
                stage(client, "test\n", 10, |_| {}).await.is_err(),
                "{invalid}"
            );
        }
        Ok(())
    }
}
