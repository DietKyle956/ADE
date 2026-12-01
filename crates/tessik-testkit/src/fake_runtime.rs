//! Test double for a Podman/Docker-compatible container runtime CLI.
//!
//! [`FakeRuntime`] owns a temporary state root and points the real
//! `tessik-fake-runtime` child process at it with three environment variables:
//! the state directory, the append-only JSONL trace, and the optional scenario
//! file. Every public invocation the fake handles is recorded in the trace, so
//! driver tests can assert on the exact argv the driver emitted. A started
//! container's declared ports are held by a hidden helper that keeps a bare TCP
//! connect working and answers a minimal HTTP/1.1 request: `200 OK` by default,
//! or the status named by the `http_status` scenario key for that container, so
//! a health probe can be made to fail while the holder runs. The fake itself is
//! a black box; nothing here reaches into its internal functions.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;
use tempfile::TempDir;

use crate::TestkitError;

/// Name of the scripted fake container runtime binary.
pub const FAKE_RUNTIME_BINARY: &str = "tessik-fake-runtime";

/// Environment variable naming the fake runtime's state directory.
const STATE_ENV: &str = "FAKE_RUNTIME_STATE";
/// Environment variable naming the append-only JSONL trace file.
const TRACE_ENV: &str = "FAKE_RUNTIME_TRACE";
/// Environment variable naming the optional scenario file.
const SCENARIO_ENV: &str = "FAKE_RUNTIME_SCENARIO_FILE";

/// One public invocation recorded in the fake runtime's trace.
///
/// `argv` mirrors the child's own arguments, `argv[0]` included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    /// The full argument vector of the invocation.
    pub argv: Vec<String>,
}

/// An isolated fake runtime state root, trace, and scenario.
///
/// The temporary root holds `state/` (networks, volumes, containers),
/// `bin/` (installed runtime names), `trace.jsonl`, and `scenario.json`.
/// Dropping the value runs the fake's `control cleanup` subcommand so no port
/// holder outlives the test, then removes the whole root.
#[derive(Debug)]
pub struct FakeRuntime {
    _tempdir: TempDir,
    binary: PathBuf,
    state_dir: PathBuf,
    trace_path: PathBuf,
    bin_dir: PathBuf,
    scenario_path: PathBuf,
}

impl FakeRuntime {
    /// Creates a fresh state root and resolves the fake runtime binary.
    pub fn new() -> Result<Self, TestkitError> {
        let tempdir = TempDir::new()?;
        let binary = crate::binary(FAKE_RUNTIME_BINARY)?;
        let state_dir = tempdir.path().join("state");
        let bin_dir = tempdir.path().join("bin");
        fs::create_dir_all(&state_dir)?;
        fs::create_dir_all(&bin_dir)?;
        let trace_path = tempdir.path().join("trace.jsonl");
        let scenario_path = tempdir.path().join("scenario.json");
        Ok(Self {
            _tempdir: tempdir,
            binary,
            state_dir,
            trace_path,
            bin_dir,
            scenario_path,
        })
    }

    /// Path of the resolved fake runtime binary.
    pub fn binary(&self) -> PathBuf {
        self.binary.clone()
    }

    /// Root directory the fake runtime stores its state under.
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// Append-only JSONL trace file.
    pub fn trace_path(&self) -> &Path {
        &self.trace_path
    }

    /// Directory [`FakeRuntime::install`] copies runtime names into.
    pub fn bin_dir(&self) -> &Path {
        &self.bin_dir
    }

    /// Writes the scenario file the fake runtime reads on the next invocation.
    pub fn scenario(&self, scenario: Value) -> Result<(), TestkitError> {
        let bytes = serde_json::to_vec_pretty(&scenario)?;
        fs::write(&self.scenario_path, bytes)?;
        Ok(())
    }

    /// Environment pairs pointing the fake runtime at this state root.
    ///
    /// The pairs are owned so callers can hand them straight to a child
    /// [`std::process::Command`] without borrowing the helper.
    pub fn env(&self) -> Vec<(OsString, OsString)> {
        vec![
            (
                OsString::from(STATE_ENV),
                self.state_dir.clone().into_os_string(),
            ),
            (
                OsString::from(TRACE_ENV),
                self.trace_path.clone().into_os_string(),
            ),
            (
                OsString::from(SCENARIO_ENV),
                self.scenario_path.clone().into_os_string(),
            ),
        ]
    }

    /// Reads every traced public invocation, oldest first.
    ///
    /// A missing trace file reads as an empty list. Control and hidden holder
    /// invocations are never traced by the fake; if a trace written by an
    /// older build contains one, it is ignored here as well.
    pub fn invocations(&self) -> Result<Vec<Invocation>, TestkitError> {
        let contents = match fs::read_to_string(&self.trace_path) {
            Ok(contents) => contents,
            Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => return Err(source.into()),
        };

        let mut invocations = Vec::new();
        for line in contents.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let value: Value = serde_json::from_str(line)?;
            let argv = value
                .get("argv")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    TestkitError::State(format!(
                        "trace line in `{}` has no argv array",
                        self.trace_path.display()
                    ))
                })?
                .iter()
                .map(|arg| {
                    arg.as_str().map(str::to_owned).ok_or_else(|| {
                        TestkitError::State(format!(
                            "trace line in `{}` has a non-string argv entry",
                            self.trace_path.display()
                        ))
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            if is_control_invocation(&argv) {
                continue;
            }
            invocations.push(Invocation { argv });
        }
        Ok(invocations)
    }

    /// Removes the trace file, if any, so later assertions start clean.
    pub fn clear_trace(&self) -> Result<(), TestkitError> {
        match fs::remove_file(&self.trace_path) {
            Ok(()) => Ok(()),
            Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(source.into()),
        }
    }

    /// Copies the fake binary to `bin_dir/<name>` and makes it executable.
    ///
    /// Tests use this to put a Podman- or Docker-named copy on a PATH without
    /// depending on the real runtime.
    pub fn install(&self, name: &str) -> Result<PathBuf, TestkitError> {
        let path = self.bin_dir.join(name);
        fs::copy(&self.binary, &path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        Ok(path)
    }

    /// Runs `tessik-fake-runtime control <args>` against this state root.
    ///
    /// Callers may pass either the subcommand alone, for example
    /// `&["cleanup"]`, or an explicit leading `control`; the word is added
    /// only when it is not already the first argument.
    pub fn control(&self, args: &[&str]) -> Result<Output, TestkitError> {
        let word = "control";
        let argv = if args.first() == Some(&word) {
            args.to_vec()
        } else {
            let mut argv = Vec::with_capacity(args.len() + 1);
            argv.push(word);
            argv.extend_from_slice(args);
            argv
        };
        self.spawn(&argv)
    }

    /// Runs the fake runtime binary with `args` as a black-box CLI invocation.
    ///
    /// Unlike [`FakeRuntime::control`], the arguments are passed through
    /// unchanged, so a test can drive any public runtime command against this
    /// state root: for example `&["rm", "-f", container]` removes a container
    /// the way an operator would, and the invocation is traced normally.
    pub fn run(&self, args: &[&str]) -> Result<Output, TestkitError> {
        self.spawn(args)
    }

    /// Runs the fake runtime binary with the final `args` against this root.
    ///
    /// The child inherits none of the test process environment; it sees only
    /// the three pairs from [`FakeRuntime::env`], a null stdin, and captured
    /// stdout and stderr.
    fn spawn(&self, args: &[&str]) -> Result<Output, TestkitError> {
        let mut command = Command::new(&self.binary);
        command
            .args(args)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in self.env() {
            command.env(key, value);
        }
        command.output().map_err(|source| TestkitError::Spawn {
            name: format!("{FAKE_RUNTIME_BINARY} {}", args.join(" ")),
            source,
        })
    }

    /// Reads the host port the holder published for `container_port`/tcp.
    pub fn container_port(
        &self,
        container: &str,
        container_port: u16,
    ) -> Result<u16, TestkitError> {
        let path = self
            .state_dir
            .join("containers")
            .join(format!("{container}.ports.json"));
        let bytes = fs::read(&path).map_err(|source| {
            if source.kind() == io::ErrorKind::NotFound {
                TestkitError::State(format!(
                    "container `{container}` has no published ports at `{}`",
                    path.display()
                ))
            } else {
                TestkitError::Io(source)
            }
        })?;
        let ports: Value = serde_json::from_slice(&bytes)?;
        let entries = ports.as_array().ok_or_else(|| {
            TestkitError::State(format!("`{}` is not a JSON array", path.display()))
        })?;
        for entry in entries {
            if entry.get("container").and_then(Value::as_u64) != Some(u64::from(container_port)) {
                continue;
            }
            let host = entry.get("host").and_then(Value::as_u64).ok_or_else(|| {
                TestkitError::State(format!(
                    "`{}` has no host port for {container_port}/tcp",
                    path.display()
                ))
            })?;
            return u16::try_from(host).map_err(|_| {
                TestkitError::State(format!(
                    "`{}` publishes out-of-range host port {host}",
                    path.display()
                ))
            });
        }
        Err(TestkitError::State(format!(
            "container `{container}` publishes no {container_port}/tcp port"
        )))
    }
}

impl Drop for FakeRuntime {
    fn drop(&mut self) {
        let _ = self.control(&["cleanup"]);
    }
}

/// Whether a traced argv names a hidden holder or control invocation.
fn is_control_invocation(argv: &[String]) -> bool {
    let is_hidden = |arg: &str| arg == "__hold" || arg == "control";
    argv.first().is_some_and(|arg| is_hidden(arg)) || argv.get(1).is_some_and(|arg| is_hidden(arg))
}
