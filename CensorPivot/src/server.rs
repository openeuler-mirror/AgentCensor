use crate::adapters::CommandAdapters;
use crate::config::Config;
use crate::engine::Engine;
use crate::error::{PivotError, Result};
use crate::model::{ClientReply, ClientRequest};
use nix::fcntl::{AT_FDCWD, RenameFlags, renameat2};
use nix::sys::socket::{getsockopt, sockopt::PeerCredentials};
use std::fs;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub type ProductionEngine = Engine<CommandAdapters, CommandAdapters, CommandAdapters>;

pub fn serve(engine: &ProductionEngine, adapters: &CommandAdapters, config: &Config) -> Result<()> {
    prepare_socket(&config.socket_path)?;
    let listener = bind_published(&config.socket_path, config.socket_mode)?;
    let _socket_guard = SocketGuard(&config.socket_path);
    for stream in listener.incoming() {
        match stream {
            Ok(mut stream) => {
                stream.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
                stream.set_write_timeout(Some(std::time::Duration::from_secs(10)))?;
                let reply = match handle(&mut stream, engine, adapters, config) {
                    Ok(reply) => reply,
                    Err(error) => ClientReply::Error {
                        code: error_code(&error).into(),
                        message: error.to_string(),
                    },
                };
                if let Err(error) = serde_json::to_writer(&mut stream, &reply)
                    .and_then(|_| stream.write_all(b"\n").map_err(serde_json::Error::io))
                {
                    eprintln!("censorpivot: failed to send reply: {error}");
                }
            }
            Err(error) => eprintln!("censorpivot: accept failed: {error}"),
        }
    }
    Ok(())
}

fn handle(
    stream: &mut UnixStream,
    engine: &ProductionEngine,
    adapters: &CommandAdapters,
    config: &Config,
) -> Result<ClientReply> {
    let actor_uid = getsockopt(&*stream, PeerCredentials)
        .map_err(|error| PivotError::Protocol(format!("cannot read peer credentials: {error}")))?
        .uid();
    let mut bytes = Vec::new();
    stream
        .take(config.max_frame_bytes as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > config.max_frame_bytes {
        return Err(PivotError::Protocol(
            "request frame exceeds configured limit".into(),
        ));
    }
    let request: ClientRequest = serde_json::from_slice(&bytes)?;
    if let ClientRequest::Execute { batch } = &request
        && !config
            .censorguard
            .allowed_groups
            .contains(&batch.guard_group)
    {
        return Err(PivotError::Invalid(
            "Guard group is not permitted by Pivot configuration".into(),
        ));
    }
    match request {
        ClientRequest::Execute { batch } => engine
            .execute(batch, actor_uid)
            .map(Box::new)
            .map(ClientReply::Transaction),
        ClientRequest::Status { transaction_id } => engine
            .status(transaction_id, actor_uid)
            .map(Box::new)
            .map(ClientReply::Transaction),
        ClientRequest::Recover => engine
            .recover(Some(actor_uid))
            .map(ClientReply::Transactions),
        ClientRequest::Doctor => Ok(ClientReply::Doctor(adapters.doctor_report())),
    }
}

/// A unique private directory that stages a socket until it is published.
///
/// The listener socket is bound inside a freshly created 0700 directory and
/// only renamed onto the configured path after its permission bits have been
/// tightened. Connecting to a pathname Unix socket requires search permission
/// on every parent directory, so while the socket lives inside the staging
/// directory no other local user can reach it — no matter how permissive the
/// process umask is.
pub(crate) struct StagingDir {
    path: PathBuf,
}

static STAGING_SEQUENCE: AtomicU64 = AtomicU64::new(0);

impl StagingDir {
    pub(crate) fn create(parent: &Path) -> io::Result<Self> {
        for _ in 0..32 {
            let sequence = STAGING_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!(".cp-{}-{sequence}", std::process::id()));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "unable to allocate a unique staging directory under {}",
                parent.display()
            ),
        ))
    }

    pub(crate) fn socket_path(&self) -> PathBuf {
        self.path.join("socket")
    }

    /// Best-effort cleanup; the socket may already have been renamed away.
    fn remove(&self) {
        let _ = fs::remove_file(self.socket_path());
        let _ = fs::remove_dir(&self.path);
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        self.remove();
    }
}

/// Atomically publishes the staged socket onto its configured path.
///
/// RENAME_NOREPLACE guarantees the configured path either does not exist yet
/// and receives the fully configured socket, or already exists and is left
/// untouched (the rename fails instead of overwriting a concurrent file).
pub(crate) fn publish_staged_socket(staged: &Path, target: &Path) -> io::Result<()> {
    renameat2(
        AT_FDCWD,
        staged,
        AT_FDCWD,
        target,
        RenameFlags::RENAME_NOREPLACE,
    )
    .map_err(io::Error::from)
}

/// Binds a control socket inside a private staging directory, applies the
/// configured mode there, and only then atomically publishes the listener at
/// `path`. Other local users cannot connect to the socket while it is still
/// world-accessible, unlike the previous bind-then-chmod sequence.
pub(crate) fn bind_published(path: &Path, mode: u32) -> Result<UnixListener> {
    // Publishing via rename must not accept a target clients cannot connect to.
    SocketAddr::from_pathname(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| PivotError::Invalid("socket_path must have a parent".into()))?;
    let staging = StagingDir::create(parent)?;
    let staged_socket = staging.socket_path();
    let listener = if SocketAddr::from_pathname(&staged_socket).is_ok() {
        UnixListener::bind(&staged_socket)?
    } else {
        // Keep the private directory without exceeding sun_path or changing cwd.
        let directory = fs::File::open(&staging.path)?;
        UnixListener::bind(format!("/proc/self/fd/{}/socket", directory.as_raw_fd()))?
    };
    if let Err(error) = fs::set_permissions(&staged_socket, fs::Permissions::from_mode(mode))
        .and_then(|()| publish_staged_socket(&staged_socket, path))
    {
        drop(listener);
        return Err(PivotError::Io(error));
    }
    Ok(listener)
}

fn prepare_socket(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| PivotError::Invalid("socket_path must have a parent".into()))?;
    fs::create_dir_all(parent)?;
    if path.exists() {
        if UnixStream::connect(path).is_ok() {
            return Err(PivotError::Conflict(format!(
                "another CensorPivot server is listening on {}",
                path.display()
            )));
        }
        fs::remove_file(path)?;
    }
    Ok(())
}

fn error_code(error: &PivotError) -> &'static str {
    match error {
        PivotError::Invalid(_) => "invalid_request",
        PivotError::Conflict(_) => "conflict",
        PivotError::Component { .. } => "component_failure",
        PivotError::Protocol(_) => "protocol_error",
        PivotError::Io(_) => "io_error",
        PivotError::Json(_) => "invalid_json",
    }
}

struct SocketGuard<'a>(&'a Path);

impl Drop for SocketGuard<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0);
    }
}

pub fn request(
    socket: &Path,
    request: &ClientRequest,
    max_reply_bytes: usize,
) -> Result<ClientReply> {
    let mut stream = UnixStream::connect(socket)?;
    serde_json::to_writer(&mut stream, request)?;
    stream.write_all(b"\n")?;
    stream.shutdown(Shutdown::Write)?;
    let mut bytes = Vec::new();
    stream
        .take(u64::try_from(max_reply_bytes).unwrap_or(u64::MAX) + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > max_reply_bytes {
        return Err(PivotError::Protocol(
            "reply frame exceeds client limit".into(),
        ));
    }
    Ok(serde_json::from_slice(&bytes)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};

    #[test]
    fn bind_published_uses_requested_mode_without_staging_leftovers() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("ctl.sock");
        let listener = bind_published(&path, 0o600).map_err(|error| match error {
            crate::error::PivotError::Io(error) => error,
            other => std::io::Error::other(other.to_string()),
        })?;

        let metadata = std::fs::symlink_metadata(&path)?;
        assert!(metadata.file_type().is_socket());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);

        // The published socket must accept connections from local clients.
        let peer = UnixStream::connect(&path)?;
        drop(peer);
        drop(listener);

        // Only the published socket may remain; staging directories must be
        // cleaned up even on the success path.
        for entry in std::fs::read_dir(directory.path())? {
            let name = entry?
                .file_name()
                .into_string()
                .map_err(|_| std::io::Error::other("non-UTF8 directory entry"))?;
            assert_eq!(name, "ctl.sock");
        }
        Ok(())
    }

    #[test]
    fn publish_never_overwrites_a_concurrent_file() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let staged = directory.path().join("staged.sock");
        let _listener = UnixListener::bind(&staged)?;
        let target = directory.path().join("ctl.sock");
        std::fs::write(&target, b"concurrent file")?;

        let error = publish_staged_socket(&staged, &target).map_err(io::Error::other);
        assert!(error.is_err());
        // The pre-existing file is left untouched.
        assert_eq!(std::fs::read(&target)?, b"concurrent file");
        Ok(())
    }

    #[test]
    fn bind_published_preserves_maximum_length_socket_paths() -> Result<()> {
        let directory = tempfile::tempdir_in("/tmp")?;
        let padding =
            107 - directory.path().as_os_str().as_encoded_bytes().len() - "/ctl.sock".len() - 1;
        let parent = directory.path().join("p".repeat(padding));
        fs::create_dir(&parent)?;
        let path = parent.join("ctl.sock");
        assert_eq!(path.as_os_str().as_encoded_bytes().len(), 107);
        let listener = bind_published(&path, 0o600)?;
        let _peer = UnixStream::connect(&path)?;
        listener.accept()?;
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read_dir(&parent)?.count(), 1);
        Ok(())
    }

    #[test]
    fn bind_published_rejects_unconnectable_target_without_leftovers() -> std::io::Result<()> {
        let directory = tempfile::tempdir_in("/tmp")?;
        let basename_len = 108 - directory.path().as_os_str().as_encoded_bytes().len() - 1;
        let path = directory.path().join("s".repeat(basename_len));
        assert_eq!(path.as_os_str().as_encoded_bytes().len(), 108);
        assert!(bind_published(&path, 0o600).is_err());
        assert_eq!(fs::read_dir(directory.path())?.count(), 0);
        Ok(())
    }
}
