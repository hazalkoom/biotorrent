//! Local transport for the validated, random endpoint published by the desktop.

use std::fs::File;
use std::io;
use std::path::Path;

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(windows)]
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};

/// Create a new discovery file. Windows inherits the profile directory's ACL.
pub(super) fn create_private_file(path: &Path) -> io::Result<File> {
    let mut options = File::options();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path)
}

#[cfg(unix)]
fn socket_dir(endpoint: &str) -> PathBuf {
    // Profile and temporary paths can exceed sun_path or differ across launchers.
    Path::new("/tmp").join(format!("biotorrent-{endpoint}"))
}

#[cfg(unix)]
fn local_uid() -> io::Result<u32> {
    // Both ends belong to us, so the kernel supplies our own effective UID.
    let (local, _peer) = UnixStream::pair()?;
    Ok(local.peer_cred()?.uid())
}

#[cfg(unix)]
fn check_peer(stream: UnixStream, uid: u32) -> io::Result<UnixStream> {
    if stream.peer_cred()?.uid() != uid {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(stream)
}

#[cfg(unix)]
pub(super) struct Listener {
    socket: UnixListener,
    directory: PathBuf,
    uid: u32,
}

#[cfg(unix)]
impl Listener {
    pub(super) fn bind(endpoint: &str) -> io::Result<Self> {
        let uid = local_uid()?;
        let directory = socket_dir(endpoint);
        // Never take over a previous endpoint, even after a crash. Only a fresh
        // directory may be used, with no access for other users even during bind.
        std::fs::DirBuilder::new().mode(0o700).create(&directory)?;
        let path = directory.join("socket");
        let socket = UnixListener::bind(&path).inspect_err(|_| {
            remove_directory(&directory);
        })?;
        let listener = Self {
            socket,
            directory,
            uid,
        };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        Ok(listener)
    }

    pub(super) async fn accept(&mut self) -> io::Result<UnixStream> {
        let (stream, _) = self.socket.accept().await?;
        check_peer(stream, self.uid)
    }
}

#[cfg(unix)]
fn remove_directory(directory: &Path) {
    if let Err(error) = std::fs::remove_dir(directory) {
        eprintln!(
            "Could not remove desktop socket directory ({})",
            error.kind()
        );
    }
}

#[cfg(unix)]
impl Drop for Listener {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(self.directory.join("socket")) {
            eprintln!("Could not remove desktop socket ({})", error.kind());
        }
        remove_directory(&self.directory);
    }
}

#[cfg(unix)]
pub(super) async fn connect(endpoint: &str) -> io::Result<UnixStream> {
    let stream = UnixStream::connect(socket_dir(endpoint).join("socket")).await?;
    check_peer(stream, local_uid()?)
}

#[cfg(windows)]
fn pipe_name(endpoint: &str) -> String {
    format!(r"\\.\pipe\biotorrent-{endpoint}")
}

#[cfg(windows)]
pub(super) struct Listener {
    name: String,
    server: NamedPipeServer,
}

#[cfg(windows)]
impl Listener {
    pub(super) fn bind(endpoint: &str) -> io::Result<Self> {
        let name = pipe_name(endpoint);
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(&name)?;
        Ok(Self { name, server })
    }

    pub(super) async fn accept(&mut self) -> io::Result<NamedPipeServer> {
        let result = self.server.connect().await;
        // Keep the pipe name continuously owned, even if a client hung up early.
        let next = ServerOptions::new()
            .reject_remote_clients(true)
            .create(&self.name)?;
        let connected = std::mem::replace(&mut self.server, next);
        result?;
        Ok(connected)
    }
}

#[cfg(windows)]
pub(super) async fn connect(endpoint: &str) -> io::Result<NamedPipeClient> {
    ClientOptions::new().open(pipe_name(endpoint))
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    fn endpoint() -> String {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
        format!("{:016x}{sequence:016x}", std::process::id())
    }

    #[test]
    fn discovery_file_is_private_and_cannot_be_replaced() -> io::Result<()> {
        let path = std::env::temp_dir().join(format!("biotorrent-discovery-{}", endpoint()));
        let mut file = create_private_file(&path)?;
        #[cfg(unix)]
        assert_eq!(file.metadata()?.permissions().mode() & 0o777, 0o600);
        file.write_all(b"first")?;
        drop(file);
        assert_eq!(
            create_private_file(&path).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read(&path)?, b"first");
        std::fs::remove_file(path)
    }

    #[tokio::test]
    async fn duplicate_bind_preserves_listener_and_successive_connections() -> io::Result<()> {
        let endpoint = endpoint();
        let mut listener = Listener::bind(&endpoint)?;
        assert!(Listener::bind(&endpoint).is_err());
        tokio::time::timeout(Duration::from_secs(5), async {
            for value in [1, 2] {
                let (mut client, mut server) =
                    tokio::try_join!(connect(&endpoint), listener.accept())?;
                client.write_u8(value).await?;
                assert_eq!(server.read_u8().await?, value);
                server.write_u8(value + 1).await?;
                assert_eq!(client.read_u8().await?, value + 1);
            }
            Ok(())
        })
        .await?
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn socket_is_private_and_removed_on_drop() -> io::Result<()> {
        let endpoint = endpoint();
        let directory = socket_dir(&endpoint);
        let listener = Listener::bind(&endpoint)?;
        assert_eq!(directory.metadata()?.permissions().mode() & 0o777, 0o700);
        let socket = directory.join("socket");
        assert_eq!(socket.metadata()?.permissions().mode() & 0o777, 0o600);
        drop(listener);
        assert!(!directory.try_exists()?);
        Ok(())
    }

    #[tokio::test]
    async fn early_disconnect_keeps_the_endpoint_owned_and_accepts_the_next_client()
    -> io::Result<()> {
        let endpoint = endpoint();
        let mut listener = Listener::bind(&endpoint)?;
        tokio::time::timeout(Duration::from_secs(5), async {
            let departing = async {
                drop(connect(&endpoint).await?);
                Ok::<_, io::Error>(())
            };
            let (departed, accepted) = tokio::join!(departing, listener.accept());
            departed?;
            // Windows may report the departed client as a connect error.
            drop(accepted);
            assert!(Listener::bind(&endpoint).is_err());
            let (mut client, mut server) = tokio::try_join!(connect(&endpoint), listener.accept())?;
            client.write_u8(7).await?;
            assert_eq!(server.read_u8().await?, 7);
            Ok(())
        })
        .await?
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_a_peer_with_a_different_uid() -> io::Result<()> {
        let (stream, _peer) = UnixStream::pair()?;
        let other_uid = local_uid()? ^ 1;
        assert_eq!(
            check_peer(stream, other_uid).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        Ok(())
    }
}
