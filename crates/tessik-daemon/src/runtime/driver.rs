//! The container runtime driver.
//!
//! Operations build argv vectors and delegate every process interaction to the
//! private `command` seam; nothing here ever runs a shell. Each create stamps
//! the managed label on the resource. Mounts render as one
//! `-v <source>:<target>` argument rather than the CSV-parsed `--mount` form,
//! so a workspace path containing a comma stays intact. Detection and
//! lifecycle semantics are documented on the parent module.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use super::command;
use super::detect::DetectionConfig;
use super::error::RuntimeError;
use super::labels::{Labels, MANAGED_LABEL, MANAGED_VALUE};

/// Command deadline applied to runtime operations that do not take a timeout.
pub const DEFAULT_COMMAND_DEADLINE: Duration = Duration::from_secs(30);

/// Extra time a stop gets beyond its container shutdown timeout.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// Deadline for an image pull.
///
/// A cold pull downloads and unpacks a whole image, which routinely exceeds
/// the short deadline used for control commands; a fixed small deadline turns
/// a slow network into a failed Session.
const PULL_DEADLINE: Duration = Duration::from_secs(600);

/// The engine flavour a [`Runtime`] drives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeKind {
    /// A rootless Podman engine found on `PATH` or the search path.
    Podman,
    /// A Docker engine found on `PATH` or the search path.
    Docker,
    /// The binary named by `TESSIK_RUNTIME`.
    Override,
}

/// How a host path is exposed inside a container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mount {
    /// A host directory bound into the container.
    Bind {
        /// Absolute host path.
        source: PathBuf,
        /// Container path the host directory appears at.
        target: String,
    },
    /// A named runtime volume mounted into the container.
    Volume {
        /// Runtime volume name.
        name: String,
        /// Container path the volume appears at.
        target: String,
    },
}

/// Everything needed to create one container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerSpec {
    /// Container name, unique within the runtime.
    pub name: String,
    /// Image reference to run.
    pub image: String,
    /// Command and arguments run inside the container.
    pub command: Vec<String>,
    /// Environment variables, rendered in key order.
    pub env: BTreeMap<String, String>,
    /// Caller labels; the managed label is added automatically.
    pub labels: Labels,
    /// Optional runtime network to attach.
    pub network: Option<String>,
    /// Container ports to publish on loopback.
    pub ports: Vec<u16>,
    /// Mounts, rendered in declaration order.
    pub mounts: Vec<Mount>,
    /// Optional working directory for the container command.
    pub workdir: Option<String>,
}

/// Lifecycle status reported by the runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerStatus {
    /// Created but never started.
    Created,
    /// Running.
    Running,
    /// Exited, cleanly or otherwise.
    Exited,
    /// Paused.
    Paused,
    /// A status this driver does not model.
    Unknown(String),
}

/// Observed state of one container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerState {
    /// Lifecycle status.
    pub status: ContainerStatus,
    /// Exit code when the runtime reports one.
    pub exit_code: Option<i32>,
    /// Published ports, container port to host port.
    pub ports: BTreeMap<u16, u16>,
}

/// Result of one completed `exec` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOutput {
    /// Exit code reported by the command inside the container.
    pub exit_code: i32,
    /// Captured stdout, decoded lossily.
    pub stdout: String,
    /// Captured stderr, decoded lossily.
    pub stderr: String,
}

/// A detected container runtime.
#[derive(Debug)]
pub struct Runtime {
    kind: RuntimeKind,
    binary: PathBuf,
    command_deadline: Duration,
    extra_env: Vec<(OsString, OsString)>,
}

impl Runtime {
    /// Builds a runtime around an already-detected engine.
    pub(crate) fn new(
        kind: RuntimeKind,
        binary: PathBuf,
        extra_env: Vec<(OsString, OsString)>,
    ) -> Self {
        Self {
            kind,
            binary,
            command_deadline: DEFAULT_COMMAND_DEADLINE,
            extra_env,
        }
    }

    /// Detects a runtime using `config`.
    pub async fn detect(config: &DetectionConfig) -> Result<Self, RuntimeError> {
        super::detect::detect(config).await
    }

    /// Returns the engine flavour.
    pub fn kind(&self) -> RuntimeKind {
        self.kind
    }

    /// Returns the resolved runtime binary path.
    pub fn binary(&self) -> &Path {
        &self.binary
    }

    /// Pulls `image` into the runtime's image store.
    ///
    /// A cold pull may take minutes, so it gets [`PULL_DEADLINE`] rather than
    /// the short deadline used for control commands.
    pub async fn pull(&self, image: &str) -> Result<(), RuntimeError> {
        let args = vec!["pull".to_owned(), image.to_owned()];
        command::checked("pull", &self.binary, &args, &self.extra_env, PULL_DEADLINE)
            .await
            .map(|_| ())
    }

    /// Creates a labeled runtime network.
    pub async fn create_network(&self, name: &str, labels: &Labels) -> Result<(), RuntimeError> {
        let mut args = vec!["network".to_owned(), "create".to_owned()];
        push_labels(&mut args, labels);
        args.push(name.to_owned());
        self.checked("network create", &args).await.map(|_| ())
    }

    /// Removes a runtime network, tolerating one that is already gone.
    pub async fn remove_network(&self, name: &str) -> Result<(), RuntimeError> {
        let args = vec!["network".to_owned(), "rm".to_owned(), name.to_owned()];
        self.remove("network remove", &args).await
    }

    /// Creates a labeled runtime volume, tolerating one that already exists.
    ///
    /// A setup cache reuses the same workspace-scoped volume across sessions,
    /// so creating a present volume is desired state. Docker reports that as
    /// success while Podman exits 125 with an `already exists` error, so both
    /// outcomes yield `Ok(())`.
    pub async fn create_volume(&self, name: &str, labels: &Labels) -> Result<(), RuntimeError> {
        const OPERATION: &str = "volume create";
        let mut args = vec!["volume".to_owned(), "create".to_owned()];
        push_labels(&mut args, labels);
        args.push(name.to_owned());
        let output = command::unchecked(
            OPERATION,
            &self.binary,
            &args,
            &self.extra_env,
            self.command_deadline,
        )
        .await?;
        if output.exit_code == Some(0) || is_already_present(&output.stderr) {
            Ok(())
        } else {
            Err(RuntimeError::command(
                OPERATION,
                output.exit_code,
                &output.stderr,
            ))
        }
    }

    /// Removes a runtime volume, tolerating one that is already gone.
    pub async fn remove_volume(&self, name: &str) -> Result<(), RuntimeError> {
        let args = vec!["volume".to_owned(), "rm".to_owned(), name.to_owned()];
        self.remove("volume remove", &args).await
    }

    /// Reports whether a named volume exists.
    ///
    /// An absent volume is data, not a failure: a nonzero exit whose stderr
    /// reports the volume missing yields `false`, while any other nonzero exit
    /// stays a command error.
    pub async fn volume_exists(&self, name: &str) -> Result<bool, RuntimeError> {
        const OPERATION: &str = "volume inspect";
        let args = vec!["volume".to_owned(), "inspect".to_owned(), name.to_owned()];
        let output = command::unchecked(
            OPERATION,
            &self.binary,
            &args,
            &self.extra_env,
            self.command_deadline,
        )
        .await?;
        if output.exit_code == Some(0) {
            Ok(true)
        } else if is_missing(&output.stderr) {
            Ok(false)
        } else {
            Err(RuntimeError::command(
                OPERATION,
                output.exit_code,
                &output.stderr,
            ))
        }
    }

    /// Creates one container from `spec`.
    pub async fn create_container(&self, spec: &ContainerSpec) -> Result<(), RuntimeError> {
        let mut args = vec!["create".to_owned(), "--name".to_owned(), spec.name.clone()];
        push_labels(&mut args, &spec.labels);
        if let Some(network) = &spec.network {
            args.push("--network".to_owned());
            args.push(network.clone());
        }
        for port in &spec.ports {
            args.push("-p".to_owned());
            args.push(format!("127.0.0.1::{port}"));
        }
        for mount in &spec.mounts {
            let spec = match mount {
                Mount::Bind { source, target } => format!("{}:{target}", source.display()),
                Mount::Volume { name, target } => format!("{name}:{target}"),
            };
            args.push("-v".to_owned());
            args.push(spec);
        }
        for (key, value) in &spec.env {
            args.push("-e".to_owned());
            args.push(format!("{key}={value}"));
        }
        if let Some(workdir) = &spec.workdir {
            args.push("-w".to_owned());
            args.push(workdir.clone());
        }
        args.push(spec.image.clone());
        args.extend(spec.command.iter().cloned());
        self.checked("create", &args).await.map(|_| ())
    }

    /// Starts a created container.
    pub async fn start_container(&self, name: &str) -> Result<(), RuntimeError> {
        let args = vec!["start".to_owned(), name.to_owned()];
        self.checked("start", &args).await.map(|_| ())
    }

    /// Stops a container, allowing `timeout` plus a grace period.
    pub async fn stop_container(&self, name: &str, timeout: Duration) -> Result<(), RuntimeError> {
        let args = vec![
            "stop".to_owned(),
            "-t".to_owned(),
            timeout.as_secs().to_string(),
            name.to_owned(),
        ];
        command::checked(
            "stop",
            &self.binary,
            &args,
            &self.extra_env,
            timeout + STOP_GRACE,
        )
        .await
        .map(|_| ())
    }

    /// Inspects a container's status, exit code, and published ports.
    pub async fn inspect_container(&self, name: &str) -> Result<ContainerState, RuntimeError> {
        let args = vec!["inspect".to_owned(), name.to_owned()];
        let output = self.checked("inspect", &args).await?;
        parse_container_state(&output.stdout)
    }

    /// Returns a container's stdout followed by its stderr.
    ///
    /// The runtime writes those streams to separate client pipes, so this
    /// concatenation keeps each stream intact but not their relative
    /// interleaving. Both streams are included because container error logs
    /// arrive on stderr.
    pub async fn logs(&self, name: &str) -> Result<String, RuntimeError> {
        let args = vec!["logs".to_owned(), name.to_owned()];
        let output = self.checked("logs", &args).await?;
        let mut logs = String::from_utf8_lossy(&output.stdout).into_owned();
        logs.push_str(&String::from_utf8_lossy(&output.stderr));
        Ok(logs)
    }

    /// Removes a container, tolerating one that is already gone.
    pub async fn remove_container(&self, name: &str) -> Result<(), RuntimeError> {
        let args = vec!["rm".to_owned(), "-f".to_owned(), name.to_owned()];
        self.remove("remove", &args).await
    }

    /// Runs `argv` inside a container and returns the target's result as data.
    ///
    /// The exit code is the target command's, not the driver's: a nonzero
    /// completion is a successful driver invocation. A runtime that fails to
    /// start the exec at all still reports a nonzero exit through
    /// [`ExecOutput`]; only spawn, deadline, and I/O failures are errors.
    pub async fn exec(
        &self,
        name: &str,
        argv: &[String],
        cwd: Option<&str>,
        env: &BTreeMap<String, String>,
        timeout: Duration,
    ) -> Result<ExecOutput, RuntimeError> {
        let mut args = vec!["exec".to_owned()];
        if let Some(cwd) = cwd {
            args.push("-w".to_owned());
            args.push(cwd.to_owned());
        }
        for (key, value) in env {
            args.push("-e".to_owned());
            args.push(format!("{key}={value}"));
        }
        args.push(name.to_owned());
        args.extend(argv.iter().cloned());

        let output =
            command::unchecked("exec", &self.binary, &args, &self.extra_env, timeout).await?;
        Ok(ExecOutput {
            exit_code: output.exit_code.unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    /// Removes a resource, treating a missing one as already removed.
    async fn remove(&self, operation: &str, args: &[String]) -> Result<(), RuntimeError> {
        let output = command::unchecked(
            operation,
            &self.binary,
            args,
            &self.extra_env,
            self.command_deadline,
        )
        .await?;
        if output.exit_code == Some(0) || is_missing(&output.stderr) {
            Ok(())
        } else {
            Err(RuntimeError::command(
                operation,
                output.exit_code,
                &output.stderr,
            ))
        }
    }

    /// Runs one invocation with the default command deadline.
    async fn checked(
        &self,
        operation: &str,
        args: &[String],
    ) -> Result<command::Output, RuntimeError> {
        command::checked(
            operation,
            &self.binary,
            args,
            &self.extra_env,
            self.command_deadline,
        )
        .await
    }
}

/// Appends sorted `--label key=value` pairs, always adding the managed label.
fn push_labels(args: &mut Vec<String>, labels: &Labels) {
    let mut merged = labels.clone();
    merged.insert(MANAGED_LABEL, MANAGED_VALUE);
    for (key, value) in merged.iter() {
        args.push("--label".to_owned());
        args.push(format!("{key}={value}"));
    }
}

/// Parses the Docker-compatible inspect document for one container.
fn parse_container_state(stdout: &[u8]) -> Result<ContainerState, RuntimeError> {
    const OPERATION: &str = "inspect";
    let invalid = |detail: String| RuntimeError::invalid_output(OPERATION, detail);

    let value: Value = serde_json::from_slice(stdout)
        .map_err(|error| invalid(format!("inspect output is not JSON: {error}")))?;
    let document = value
        .as_array()
        .and_then(|documents| documents.first())
        .ok_or_else(|| invalid("inspect output has no container document".to_owned()))?;

    let state = document
        .get("State")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("inspect document has no State object".to_owned()))?;
    let status = match state.get("Status").and_then(Value::as_str) {
        Some("created") => ContainerStatus::Created,
        Some("running") => ContainerStatus::Running,
        Some("exited") => ContainerStatus::Exited,
        Some("paused") => ContainerStatus::Paused,
        Some(other) => ContainerStatus::Unknown(other.to_owned()),
        None => return Err(invalid("inspect State has no Status".to_owned())),
    };
    let exit_code = match state.get("ExitCode") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_i64()
                .and_then(|code| i32::try_from(code).ok())
                .ok_or_else(|| invalid("inspect State.ExitCode is not an integer".to_owned()))?,
        ),
    };

    let mut ports = BTreeMap::new();
    if let Some(bindings) = document
        .get("NetworkSettings")
        .and_then(|settings| settings.get("Ports"))
        .and_then(Value::as_object)
    {
        for (spec, entries) in bindings {
            let Some(port) = spec.strip_suffix("/tcp") else {
                continue;
            };
            let container_port: u16 = port
                .parse()
                .map_err(|_| invalid(format!("unexpected published port `{spec}`")))?;
            let Some(entry) = entries.as_array().and_then(|entries| entries.first()) else {
                continue;
            };
            let host = entry
                .get("HostPort")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid(format!("published port `{spec}` has no HostPort")))?;
            let host_port: u16 = host.parse().map_err(|_| {
                invalid(format!(
                    "published port `{spec}` has invalid HostPort `{host}`"
                ))
            })?;
            ports.insert(container_port, host_port);
        }
    }

    Ok(ContainerState {
        status,
        exit_code,
        ports,
    })
}

/// Whether runtime stderr reports the resource is already absent.
fn is_missing(stderr: &[u8]) -> bool {
    let stderr = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    stderr.contains("no such") || stderr.contains("not found")
}

/// Whether runtime stderr reports the resource already exists.
///
/// Docker's `volume create` is idempotent and exits 0 for a duplicate name,
/// but Podman is not: it exits 125 with `Error: volume with name <name>
/// already exists: volume already exists`. A create that finds its target
/// present has reached the desired state either way, so the message decides
/// between success and a real command failure.
fn is_already_present(stderr: &[u8]) -> bool {
    let stderr = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    stderr.contains("already exists")
}
