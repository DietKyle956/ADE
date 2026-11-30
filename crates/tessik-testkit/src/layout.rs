//! Filesystem layout the testkit points a spawned daemon at.
//!
//! A [`DaemonLayout`] is a plain description of where the daemon's Unix
//! socket, runtime directory, and data directory live. Two constructors cover
//! the shapes tests need: [`DaemonLayout::from_root`] derives the usual
//! `root/runtime` + `root/data` split, while [`DaemonLayout::explicit`] honours
//! caller-chosen socket and data paths verbatim. Creating the directories is a
//! separate step ([`DaemonLayout::create_owned_dirs`]) so the value itself
//! stays inert and cheap to clone.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use tessik_protocol::paths::{
    DAEMON_LOG_FILE, INSTANCE_LOCK_FILE, PID_FILE, SOCKET_FILE, SPAWN_LOCK_FILE,
};

use crate::TestkitError;

/// Where a daemon's socket, runtime directory, and data directory live.
///
/// The runtime directory is the daemon's private working directory: it holds
/// the Unix socket, the pid file, the instance and spawn locks, and whatever
/// ephemeral state the daemon needs. The data directory holds durable state
/// and the daemon log. Callers that want the daemon to keep its files across a
/// restart pass the same layout again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonLayout {
    socket: PathBuf,
    runtime_dir: PathBuf,
    data_dir: PathBuf,
}

impl DaemonLayout {
    /// Derives the conventional layout beneath `root`.
    ///
    /// The runtime directory is `root/runtime`, the data directory is
    /// `root/data`, and the socket is `runtime/tessikd.sock`.
    pub fn from_root(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref();
        let runtime_dir = root.join("runtime");
        let socket = runtime_dir.join(SOCKET_FILE);
        let data_dir = root.join("data");
        Self {
            socket,
            runtime_dir,
            data_dir,
        }
    }

    /// Uses caller-chosen socket and data paths verbatim.
    ///
    /// The runtime directory is the socket's parent directory, since that is
    /// where the daemon writes its pid file and locks. A socket path with no
    /// parent directory falls back to `/`.
    pub fn explicit(socket: impl Into<PathBuf>, data_dir: impl Into<PathBuf>) -> Self {
        let socket = socket.into();
        let runtime_dir = socket
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/"));
        let data_dir = data_dir.into();
        Self {
            socket,
            runtime_dir,
            data_dir,
        }
    }

    /// The Unix socket the daemon listens on.
    pub fn socket_path(&self) -> &Path {
        &self.socket
    }

    /// The daemon's private runtime directory, normally the socket's parent.
    ///
    /// This directory holds the instance lock, the pid file, and the spawn
    /// lock next to the socket.
    pub fn runtime_dir(&self) -> &Path {
        &self.runtime_dir
    }

    /// The directory holding durable daemon state and the daemon log.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// The instance lock file guarding a single daemon per runtime directory.
    pub fn instance_lock_path(&self) -> PathBuf {
        self.runtime_dir.join(INSTANCE_LOCK_FILE)
    }

    /// The file in which the daemon publishes the pid of its process.
    pub fn pid_file_path(&self) -> PathBuf {
        self.runtime_dir.join(PID_FILE)
    }

    /// The lock file serialising concurrent daemon spawns.
    pub fn spawn_lock_path(&self) -> PathBuf {
        self.runtime_dir.join(SPAWN_LOCK_FILE)
    }

    /// The log file the daemon appends diagnostics to, inside the data dir.
    pub fn daemon_log_path(&self) -> PathBuf {
        self.data_dir.join(DAEMON_LOG_FILE)
    }

    /// Creates the runtime and data directories, recursively, mode `0700`.
    ///
    /// Both directories are created if missing and their permissions are
    /// forced to owner-only even when an existing directory had looser modes,
    /// so a shared parent such as `/tmp` cannot expose daemon state.
    pub fn create_owned_dirs(&self) -> Result<(), TestkitError> {
        for dir in [&self.runtime_dir, &self.data_dir] {
            fs::create_dir_all(dir)?;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }
}
