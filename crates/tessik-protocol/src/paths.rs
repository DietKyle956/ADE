//! Per-user filesystem locations shared by the daemon, the CLI, and tests.
//!
//! Resolution follows the usual precedence: an explicit command-line flag
//! wins over an environment override, which wins over an XDG default. Every
//! path the caller supplied explicitly (flag, environment, or XDG variable)
//! must be absolute; Tessik's own defaults are the only paths it owns and
//! locks down with mode 0700.

use std::io;
use std::path::{Path, PathBuf};

/// Directory name used under the XDG runtime and data roots.
pub const APP_DIR: &str = "tessik";

/// Name of the daemon's Unix socket file.
pub const SOCKET_FILE: &str = "tessikd.sock";

/// Name of the daemon's instance-lock file in the runtime directory.
///
/// The single-instance guarantee is a non-blocking advisory lock on this file
/// held for the daemon's lifetime.
pub const INSTANCE_LOCK_FILE: &str = "tessikd.lock";

/// Name of the daemon's pid file in the runtime directory.
///
/// Written atomically after the instance lock is held and removed before the
/// lock is released.
pub const PID_FILE: &str = "tessikd.pid";

/// Name of the cross-process client auto-spawn lock in the runtime directory.
///
/// Clients take this lock to choose exactly one spawner.
pub const SPAWN_LOCK_FILE: &str = "tessikd.spawn.lock";

/// Name of the auto-spawn daemon log in the data directory.
///
/// A spawned daemon writes stdout and stderr here, away from the client's
/// stdio.
pub const DAEMON_LOG_FILE: &str = "daemon.log";

/// Environment variable holding an explicit socket path.
pub const SOCKET_ENV: &str = "TESSIK_SOCKET";

/// Environment variable holding an explicit data directory.
pub const DATA_DIR_ENV: &str = "TESSIK_DATA_DIR";

/// Environment-derived inputs to path resolution.
///
/// Tests construct this directly; binaries normally start from
/// [`PathInputs::from_env`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PathInputs {
    pub socket_env: Option<PathBuf>,
    pub data_dir_env: Option<PathBuf>,
    pub xdg_runtime_dir: Option<PathBuf>,
    pub xdg_data_home: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub temp_dir: Option<PathBuf>,
    pub uid: Option<u32>,
}

impl PathInputs {
    /// Reads the process environment once. Empty values count as unset.
    pub fn from_env() -> Self {
        Self {
            socket_env: env_path(SOCKET_ENV),
            data_dir_env: env_path(DATA_DIR_ENV),
            xdg_runtime_dir: env_path("XDG_RUNTIME_DIR"),
            xdg_data_home: env_path("XDG_DATA_HOME"),
            home: env_path("HOME"),
            temp_dir: Some(std::env::temp_dir()),
            uid: Some(unsafe { libc::geteuid() }),
        }
    }
}

/// Where the daemon listens and which directory must exist first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SocketPath {
    pub socket: PathBuf,
    /// Directory that must exist before binding; Tessik-owned dirs get mode 0700.
    pub runtime_dir: PathBuf,
    /// True when Tessik owns runtime_dir and must enforce 0700 even if it existed.
    pub owns_runtime_dir: bool,
}

/// Where Tessik stores persistent daemon data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataPath {
    pub data_dir: PathBuf,
    /// True when Tessik owns data_dir and must enforce 0700 even if it existed.
    pub owns_data_dir: bool,
}

/// Both locations at once, for callers that need the daemon's full layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPaths {
    pub socket: PathBuf,
    pub runtime_dir: PathBuf,
    pub data_dir: PathBuf,
    pub owns_runtime_dir: bool,
    pub owns_data_dir: bool,
}

/// Path resolution failures.
///
/// `Display` is implemented by hand rather than derived: thiserror treats any
/// field named `source` as the error source, but the contract names the
/// offending flag or variable `source` and it is a `&'static str`.
#[derive(Debug)]
pub enum PathError {
    Relative { source: &'static str, path: PathBuf },
    MissingRuntimeDir,
    MissingDataDir,
    UserId(std::io::Error),
}

impl std::fmt::Display for PathError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Relative { source, path } => {
                write!(f, "`{source}` path must be absolute: {}", path.display())
            }
            Self::MissingRuntimeDir => f.write_str(
                "cannot determine a runtime directory: XDG_RUNTIME_DIR is unset and no per-user temp directory is available",
            ),
            Self::MissingDataDir => {
                f.write_str("cannot determine a data directory: XDG_DATA_HOME and HOME are unset")
            }
            Self::UserId(error) => write!(f, "cannot determine the current user id: {error}"),
        }
    }
}

impl std::error::Error for PathError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::UserId(error) => Some(error),
            Self::Relative { .. } | Self::MissingRuntimeDir | Self::MissingDataDir => None,
        }
    }
}

/// Resolves the socket path: flag, then `TESSIK_SOCKET`, then the default
/// runtime directory.
pub fn resolve_socket(
    socket_flag: Option<&Path>,
    inputs: &PathInputs,
) -> Result<SocketPath, PathError> {
    if let Some(path) = socket_flag {
        return explicit_socket("--socket", path);
    }
    if let Some(path) = inputs.socket_env.as_deref() {
        return explicit_socket(SOCKET_ENV, path);
    }

    let runtime_dir = match inputs.xdg_runtime_dir.as_deref() {
        Some(path) => require_absolute("XDG_RUNTIME_DIR", path)?.join(APP_DIR),
        None => {
            let temp_dir = inputs
                .temp_dir
                .as_deref()
                .ok_or(PathError::MissingRuntimeDir)?;
            let temp_dir = require_absolute("TMPDIR", temp_dir)?;
            let uid = inputs.uid.ok_or_else(|| {
                PathError::UserId(io::Error::new(
                    io::ErrorKind::NotFound,
                    "current user id is unavailable",
                ))
            })?;
            temp_dir.join(format!("tessik-{uid}"))
        }
    };

    Ok(SocketPath {
        socket: runtime_dir.join(SOCKET_FILE),
        runtime_dir,
        owns_runtime_dir: true,
    })
}

/// Resolves the data directory: flag, then `TESSIK_DATA_DIR`, then the XDG
/// data home, then `$HOME/.local/share`.
pub fn resolve_data_dir(
    data_flag: Option<&Path>,
    inputs: &PathInputs,
) -> Result<DataPath, PathError> {
    if let Some(path) = data_flag {
        return Ok(DataPath {
            data_dir: require_absolute("--data-dir", path)?.to_path_buf(),
            owns_data_dir: false,
        });
    }
    if let Some(path) = inputs.data_dir_env.as_deref() {
        return Ok(DataPath {
            data_dir: require_absolute(DATA_DIR_ENV, path)?.to_path_buf(),
            owns_data_dir: false,
        });
    }
    if let Some(path) = inputs.xdg_data_home.as_deref() {
        return Ok(DataPath {
            data_dir: require_absolute("XDG_DATA_HOME", path)?.join(APP_DIR),
            owns_data_dir: true,
        });
    }
    if let Some(home) = inputs.home.as_deref() {
        return Ok(DataPath {
            data_dir: require_absolute("HOME", home)?
                .join(".local/share")
                .join(APP_DIR),
            owns_data_dir: true,
        });
    }

    Err(PathError::MissingDataDir)
}

/// Resolves both locations. Callers that only need the socket must call
/// [`resolve_socket`] so an unresolvable data directory cannot fail them.
pub fn resolve(
    socket_flag: Option<&Path>,
    data_flag: Option<&Path>,
    inputs: &PathInputs,
) -> Result<ResolvedPaths, PathError> {
    let socket = resolve_socket(socket_flag, inputs)?;
    let data = resolve_data_dir(data_flag, inputs)?;

    Ok(ResolvedPaths {
        socket: socket.socket,
        runtime_dir: socket.runtime_dir,
        data_dir: data.data_dir,
        owns_runtime_dir: socket.owns_runtime_dir,
        owns_data_dir: data.owns_data_dir,
    })
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn require_absolute<'a>(source: &'static str, path: &'a Path) -> Result<&'a Path, PathError> {
    if path.is_absolute() {
        Ok(path)
    } else {
        Err(PathError::Relative {
            source,
            path: path.to_path_buf(),
        })
    }
}

fn explicit_socket(source: &'static str, path: &Path) -> Result<SocketPath, PathError> {
    let path = require_absolute(source, path)?;
    Ok(SocketPath {
        socket: path.to_path_buf(),
        runtime_dir: path
            .parent()
            .unwrap_or_else(|| Path::new("/"))
            .to_path_buf(),
        owns_runtime_dir: false,
    })
}
