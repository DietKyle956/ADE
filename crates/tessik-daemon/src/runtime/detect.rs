//! Container runtime detection and its cached handle.
//!
//! Detection order is fixed: an explicit `TESSIK_RUNTIME` override wins and is
//! probed alone; otherwise `podman` is tried before `docker`. A candidate must
//! answer `<bin> --version` with exit code 0, and Podman must additionally
//! report a rootless engine through
//! `info --format {{.Host.Security.Rootless}}`. Rootful, broken, or missing
//! candidates fall through to the next one.
//!
//! [`DetectionConfig::search_path`] restricts resolution to exactly one
//! directory, which tests use to install stand-in runtime binaries. An unset
//! search path scans `PATH`.

use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::OnceCell;

use super::command;
use super::driver::{Runtime, RuntimeKind};
use super::error::RuntimeError;

/// Environment variable naming an explicit runtime binary to use.
const TESSIK_RUNTIME_ENV: &str = "TESSIK_RUNTIME";

/// Deadline applied to detection probes when a config uses the default.
const DEFAULT_DETECTION_DEADLINE: Duration = Duration::from_secs(10);

/// Candidates tried, in order, when no override is configured.
const CANDIDATES: [&str; 2] = ["podman", "docker"];

/// The Podman format query that reports whether the engine is rootless.
const ROOTLESS_FORMAT: &str = "{{.Host.Security.Rootless}}";

/// Inputs that steer runtime detection.
#[derive(Debug, Clone)]
pub struct DetectionConfig {
    /// An explicit runtime binary; when set, no other candidate is probed.
    pub override_binary: Option<PathBuf>,
    /// A directory to resolve candidates in instead of scanning `PATH`.
    pub search_path: Option<PathBuf>,
    /// Deadline for each detection probe.
    pub command_deadline: Duration,
    /// Extra environment pairs added to every runtime child invocation.
    pub extra_env: Vec<(OsString, OsString)>,
}

impl Default for DetectionConfig {
    /// Uses `TESSIK_RUNTIME` for the override when it is set and non-empty.
    fn default() -> Self {
        Self {
            override_binary: env::var_os(TESSIK_RUNTIME_ENV)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            search_path: None,
            command_deadline: DEFAULT_DETECTION_DEADLINE,
            extra_env: Vec::new(),
        }
    }
}

/// Detects a usable container runtime.
///
/// Detection probes use `config.command_deadline`; the returned [`Runtime`]
/// runs driver operations under its own default command deadline.
pub async fn detect(config: &DetectionConfig) -> Result<Runtime, RuntimeError> {
    if let Some(path) = &config.override_binary {
        if version_ok(path, config).await {
            return Ok(Runtime::new(
                RuntimeKind::Override,
                path.clone(),
                config.extra_env.clone(),
            ));
        }
        return Err(unavailable(vec![path.display().to_string()]));
    }

    for name in CANDIDATES {
        let Some(path) = resolve(name, config.search_path.as_deref()) else {
            continue;
        };
        if !version_ok(&path, config).await {
            continue;
        }
        let kind = match name {
            "podman" => RuntimeKind::Podman,
            _ => RuntimeKind::Docker,
        };
        if kind == RuntimeKind::Podman && !rootless_ok(&path, config).await {
            continue;
        }
        return Ok(Runtime::new(kind, path, config.extra_env.clone()));
    }

    Err(unavailable(CANDIDATES.map(str::to_owned).to_vec()))
}

/// Caches the first successful detection for a process.
///
/// Only success is cached, so a failed detection is retried on the next
/// [`RuntimeHandle::get`]; concurrent and repeated successful calls share one
/// detection and one [`Runtime`].
#[derive(Debug)]
pub struct RuntimeHandle {
    config: DetectionConfig,
    runtime: OnceCell<Arc<Runtime>>,
}

impl RuntimeHandle {
    /// Creates a handle that detects on first use with `config`.
    pub fn new(config: DetectionConfig) -> Self {
        Self {
            config,
            runtime: OnceCell::new(),
        }
    }

    /// Returns the detected runtime, detecting at most once on success.
    pub async fn get(&self) -> Result<Arc<Runtime>, RuntimeError> {
        self.runtime
            .get_or_try_init(|| async { detect(&self.config).await.map(Arc::new) })
            .await
            .map(Arc::clone)
    }
}

/// Attempts a detection probe before giving up on a transient spawn failure.
///
/// A loaded host can fail to spawn a child with `EAGAIN` or a similar
/// transient error; that says nothing about whether the runtime is usable, so
/// an I/O failure is retried a small number of times. Nonzero exits and
/// deadline failures are not retried: they are the probe's real answer.
const PROBE_ATTEMPTS: usize = 3;

/// Delay between retried detection probes.
const PROBE_RETRY_DELAY: Duration = Duration::from_millis(25);

/// Runs one detection probe, retrying transient spawn failures.
async fn probe(path: &Path, args: &[String], config: &DetectionConfig) -> Option<command::Output> {
    for attempt in 0..PROBE_ATTEMPTS {
        match command::unchecked(
            "detect",
            path,
            args,
            &config.extra_env,
            config.command_deadline,
        )
        .await
        {
            Ok(output) => return Some(output),
            Err(RuntimeError::Io { .. }) if attempt + 1 < PROBE_ATTEMPTS => {
                tokio::time::sleep(PROBE_RETRY_DELAY).await;
            }
            Err(_) => return None,
        }
    }
    None
}

/// Reports whether `<path> --version` exits successfully.
async fn version_ok(path: &Path, config: &DetectionConfig) -> bool {
    let args = vec!["--version".to_owned()];
    probe(path, &args, config)
        .await
        .is_some_and(|output| output.exit_code == Some(0))
}

/// Reports whether Podman describes itself as rootless.
async fn rootless_ok(path: &Path, config: &DetectionConfig) -> bool {
    let args = vec![
        "info".to_owned(),
        "--format".to_owned(),
        ROOTLESS_FORMAT.to_owned(),
    ];
    match probe(path, &args, config).await {
        Some(output) if output.exit_code == Some(0) => {
            String::from_utf8_lossy(&output.stdout).trim() == "true"
        }
        _ => false,
    }
}

/// Resolves a candidate name to the first existing file to probe.
fn resolve(name: &str, search_path: Option<&Path>) -> Option<PathBuf> {
    if let Some(directory) = search_path {
        let candidate = directory.join(name);
        return candidate.is_file().then_some(candidate);
    }
    let path = env::var_os("PATH")?;
    env::split_paths(&path)
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
}

/// Builds the unavailable-runtime failure with the operator remedy.
fn unavailable(candidates: Vec<String>) -> RuntimeError {
    RuntimeError::unavailable(
        candidates,
        format!(
            "install podman or docker and put it on PATH, or set {TESSIK_RUNTIME_ENV} \
             to the runtime binary to use"
        ),
    )
}
