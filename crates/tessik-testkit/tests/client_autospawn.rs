//! Black-box tests for the CLI connecting to or auto-spawning a daemon.
//!
//! Every test drives the real `tessik` CLI and the real `tessikd` daemon over
//! real Unix sockets, asserting observable bytes, exit codes, file modes, pid
//! files, and `/proc` command lines. Nothing here reaches into client or
//! daemon internals: the public seams are the processes, the testkit layout,
//! and the typed client.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;
use std::process::Stdio;
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tessik_protocol::Client;
use tessik_testkit::{DaemonLayout, TestDaemon, binary};
use tokio::process::Command;

/// The contract line the CLI prints for a successful handshake.
const CONTRACT_LINE: &str = "contract 0.1.0 (protocol 1, min client 1)";
/// The exact stdout of a successful `tessik version` run.
const VERSION_STDOUT: &str = "tessik 0.1.0\ncontract 0.1.0 (protocol 1, min client 1)\n";
/// How often the tests re-check a file or a process.
const POLL_INTERVAL: Duration = Duration::from_millis(25);
/// How long a test waits for a daemon to make observable progress.
const PROGRESS_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the guard waits for a SIGTERMed daemon to remove its socket.
const STOP_TIMEOUT: Duration = Duration::from_secs(3);
/// How long the guard waits for a signalled daemon to disappear.
const EXIT_GRACE: Duration = Duration::from_secs(2);

/// Renders captured bytes for assertion messages.
fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Asserts `path` has exactly `expected` permission bits.
fn assert_mode(path: &Path, expected: u32) {
    let metadata = fs::symlink_metadata(path)
        .unwrap_or_else(|error| panic!("cannot stat `{}`: {error}", path.display()));
    let mode = metadata.permissions().mode() & 0o777;
    assert_eq!(
        mode,
        expected,
        "`{}` should have mode {expected:o}, found {mode:o}",
        path.display()
    );
}

/// Reads a pid file, returning `None` while it is absent or unparsable.
fn read_pid(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse::<u32>().ok()
}

/// Reports whether signal 0 can be delivered to `pid`.
fn pid_alive(pid: u32) -> bool {
    // SAFETY: signal 0 performs no delivery; it only probes for the process.
    (unsafe { libc::kill(pid as libc::pid_t, 0) }) == 0
}

/// Reads the process group of `pid` from `/proc/<pid>/stat`.
///
/// The comm field is parenthesised and may itself contain spaces or `)`, so
/// the parse starts after the last `)`: the remaining fields begin with
/// state, then ppid, then pgrp. Field indices after that split are 0-based.
fn process_group(pid: u32) -> u32 {
    let path = format!("/proc/{pid}/stat");
    let stat =
        fs::read_to_string(&path).unwrap_or_else(|error| panic!("cannot read `{path}`: {error}"));
    let (_, fields) = stat
        .rsplit_once(')')
        .unwrap_or_else(|| panic!("`{path}` has no comm field: {stat}"));
    let mut fields = fields.split_whitespace();
    let _state = fields
        .next()
        .unwrap_or_else(|| panic!("`{path}` has no state field: {stat}"));
    let _ppid = fields
        .next()
        .unwrap_or_else(|| panic!("`{path}` has no ppid field: {stat}"));
    fields
        .next()
        .unwrap_or_else(|| panic!("`{path}` has no pgrp field: {stat}"))
        .parse::<u32>()
        .unwrap_or_else(|error| panic!("`{path}` has an unparsable pgrp: {error}"))
}

/// Collects the pids whose command line contains `fragment` as one argument.
///
/// Arguments are read from `/proc/<pid>/cmdline`, which separates them with
/// NUL bytes. Matching a whole argument keeps the scan from picking up a
/// process that merely mentions the fragment inside a longer string.
fn pids_with_cmdline_fragment(fragment: &str) -> Vec<u32> {
    let mut pids = Vec::new();
    let entries = fs::read_dir("/proc").expect("procfs should be readable");
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(bytes) = fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let mut argument = Vec::new();
        let mut matched = false;
        // The trailing NUL flushes a final argument that lacks a terminator.
        for byte in bytes.iter().copied().chain(std::iter::once(0)) {
            if byte == 0 {
                if argument == fragment.as_bytes() {
                    matched = true;
                    break;
                }
                argument.clear();
            } else {
                argument.push(byte);
            }
        }
        if matched {
            pids.push(pid);
        }
    }
    pids
}

/// Builds a `tessik ... version` invocation with a cleared environment.
fn version_command(layout: &DaemonLayout) -> Command {
    let cli = binary("tessik").expect("tessik CLI should be built");
    let mut command = Command::new(cli);
    command
        .arg("--socket")
        .arg(layout.socket_path())
        .arg("--data-dir")
        .arg(layout.data_dir())
        .arg("version")
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

/// Runs one `tessik ... version` invocation to completion.
async fn run_version(layout: &DaemonLayout) -> std::process::Output {
    version_command(layout)
        .spawn()
        .expect("tessik CLI should start")
        .wait_with_output()
        .await
        .expect("tessik CLI should be waitable")
}

/// Asserts a completed CLI run succeeded and printed the contract line.
fn assert_version_output(output: &std::process::Output, context: &str) {
    assert!(
        output.status.success(),
        "{context} failed with {}; stderr: {}",
        output.status,
        text(&output.stderr)
    );
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains(CONTRACT_LINE),
        "{context} should print `{CONTRACT_LINE}`; stdout: {stdout}"
    );
}

/// A daemon started through the CLI, stopped by signal and reaped by `Drop`.
///
/// The guard owns the temporary root so a panicking test still removes the
/// whole tree. [`SpawnedDaemon::stop`] reads the pid file, sends `SIGTERM`,
/// waits up to [`STOP_TIMEOUT`] for the socket file to disappear, and falls
/// back to `SIGKILL`. Repeating the stop path a second time is a no-op.
struct SpawnedDaemon {
    _root: TempDir,
    layout: DaemonLayout,
    stopped: bool,
}

impl SpawnedDaemon {
    /// Takes ownership of `root` and the [`DaemonLayout`] derived from it.
    fn new(root: TempDir, layout: DaemonLayout) -> Self {
        Self {
            _root: root,
            layout,
            stopped: false,
        }
    }

    /// The daemon's published pid, if it has published one yet.
    fn pid(&self) -> Option<u32> {
        read_pid(&self.layout.pid_file_path())
    }

    /// Stops the daemon if it is still running and removes its socket.
    fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;

        let Some(pid) = self.pid() else {
            return;
        };
        if !pid_alive(pid) {
            return;
        }
        // SAFETY: the pid came from the daemon's own pid file and was just
        // probed, so it names the process this guard owns.
        if (unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) }) != 0 {
            return;
        }
        if wait_for_socket_removal(&self.layout, STOP_TIMEOUT) {
            wait_until_gone(pid, EXIT_GRACE);
            return;
        }
        // The daemon ignored SIGTERM; SIGKILL cannot be ignored, but it can
        // leave the socket file behind for the owned `TempDir` to remove.
        // SAFETY: as above, the probe and pid file establish the target.
        let _ = unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        wait_until_gone(pid, EXIT_GRACE);
    }
}

impl Drop for SpawnedDaemon {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Waits until the layout's socket file is gone, or the timeout expires.
fn wait_for_socket_removal(layout: &DaemonLayout, timeout: Duration) -> bool {
    let started = Instant::now();
    while started.elapsed() < timeout {
        if !layout.socket_path().exists() {
            return true;
        }
        thread::sleep(POLL_INTERVAL);
    }
    !layout.socket_path().exists()
}

/// Waits until `pid` is gone, best effort within `timeout`.
fn wait_until_gone(pid: u32, timeout: Duration) {
    let started = Instant::now();
    while started.elapsed() < timeout {
        if !pid_alive(pid) {
            return;
        }
        thread::sleep(POLL_INTERVAL);
    }
}

#[tokio::test]
async fn eight_racing_clients_spawn_exactly_one_daemon() {
    let root = tempfile::tempdir().expect("temporary directory should be created");
    let layout = DaemonLayout::from_root(root.path());
    let mut daemon = SpawnedDaemon::new(root, layout.clone());
    let socket = layout
        .socket_path()
        .to_str()
        .expect("the socket path should be UTF-8")
        .to_owned();

    let mut children = Vec::new();
    for index in 0..8 {
        children.push(
            version_command(&layout)
                .spawn()
                .unwrap_or_else(|error| panic!("client {index} should start: {error}")),
        );
    }
    for (index, child) in children.into_iter().enumerate() {
        let output = child
            .wait_with_output()
            .await
            .unwrap_or_else(|error| panic!("client {index} should be waitable: {error}"));
        assert_version_output(&output, &format!("racing client {index}"));
    }

    let pids = pids_with_cmdline_fragment(&socket);
    assert_eq!(
        pids.len(),
        1,
        "exactly one daemon should serve `{socket}`; live pids: {pids:?}"
    );
    let daemon_pid = pids[0];
    let published = read_pid(&layout.pid_file_path()).expect("the daemon should publish its pid");
    assert_eq!(
        published, daemon_pid,
        "the pid file should name the surviving daemon"
    );

    assert_mode(layout.runtime_dir(), 0o700);
    assert_mode(layout.data_dir(), 0o700);
    assert_mode(layout.socket_path(), 0o600);
    assert_mode(&layout.spawn_lock_path(), 0o600);
    assert_mode(&layout.daemon_log_path(), 0o600);

    let client = Client::connect(layout.socket_path())
        .await
        .expect("the survivor should complete the contract handshake");
    client.close().await;

    daemon.stop();
    assert!(
        !layout.socket_path().exists(),
        "the stopped daemon should remove its socket"
    );
}

#[tokio::test]
async fn spawned_daemon_survives_the_client() {
    let root = tempfile::tempdir().expect("temporary directory should be created");
    let layout = DaemonLayout::from_root(root.path());
    let mut daemon = SpawnedDaemon::new(root, layout.clone());

    let output = run_version(&layout).await;
    assert_version_output(&output, "auto-spawning client");

    let pid = daemon
        .pid()
        .expect("the detached daemon should publish its pid");
    assert!(pid_alive(pid), "daemon pid {pid} should outlive the client");
    assert_eq!(
        process_group(pid),
        pid,
        "daemon pid {pid} should lead its own process group, proving the spawner \
         detached it with process_group(0)"
    );

    let client = Client::connect(layout.socket_path())
        .await
        .expect("the surviving daemon should complete the handshake");
    client.close().await;
    assert!(
        pid_alive(pid),
        "daemon pid {pid} should outlive a disconnected client"
    );

    daemon.stop();
    assert!(
        !layout.socket_path().exists(),
        "the stopped daemon should remove its socket"
    );
}

#[tokio::test]
async fn client_stdio_is_never_inherited_by_the_spawned_daemon() {
    let root = tempfile::tempdir().expect("temporary directory should be created");
    let layout = DaemonLayout::from_root(root.path());
    let wrapper = root.path().join("tessikd-wrapper.sh");
    let real_daemon = binary("tessikd").expect("tessikd should be built");
    let script = format!(
        "#!/bin/sh\n\
         if read line; then exit 9; fi\n\
         echo spawn-stdout-marker\n\
         echo spawn-stderr-marker >&2\n\
         exec '{}' \"$@\"\n",
        real_daemon.display()
    );
    fs::write(&wrapper, script).expect("the wrapper should be written");
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755))
        .expect("the wrapper should become executable");

    let mut daemon = SpawnedDaemon::new(root, layout.clone());

    let cli = binary("tessik").expect("tessik CLI should be built");
    let mut command = std::process::Command::new(cli);
    command
        .arg("--socket")
        .arg(layout.socket_path())
        .arg("--data-dir")
        .arg(layout.data_dir())
        .arg("version")
        .env_clear()
        .env(tessik_protocol::DAEMON_BIN_ENV, &wrapper)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("tessik CLI should start");

    // Hold the write end open while the CLI runs: a daemon that inherited
    // this descriptor would read `hello` and the wrapper would exit 9.
    let mut stdin = child
        .stdin
        .take()
        .expect("the CLI should have a stdin pipe");
    stdin
        .write_all(b"hello\n")
        .expect("the test should write to the CLI's stdin");
    stdin.flush().expect("the test's write should be flushed");

    let output = child
        .wait_with_output()
        .expect("tessik CLI should be waitable");
    drop(stdin);

    assert!(
        output.status.success(),
        "auto-spawning client failed with {}; stderr: {}",
        output.status,
        text(&output.stderr)
    );
    assert_eq!(
        text(&output.stdout),
        VERSION_STDOUT,
        "the CLI should print only its own output"
    );
    assert!(
        output.stderr.is_empty(),
        "stderr should be empty, found: {}",
        text(&output.stderr)
    );

    let log = fs::read_to_string(layout.daemon_log_path())
        .expect("the daemon log should have been created");
    assert!(
        log.contains("spawn-stdout-marker"),
        "the daemon log should hold the child's stdout; log: {log}"
    );
    assert!(
        log.contains("spawn-stderr-marker"),
        "the daemon log should hold the child's stderr; log: {log}"
    );
    assert_mode(&layout.daemon_log_path(), 0o600);

    daemon.stop();
    assert!(
        !layout.socket_path().exists(),
        "the stopped daemon should remove its socket"
    );
}

#[tokio::test]
async fn exit_75_is_benign_and_the_client_connects_to_the_winner() {
    let root = tempfile::tempdir().expect("temporary directory should be created");
    let layout = DaemonLayout::from_root(root.path());
    layout
        .create_owned_dirs()
        .expect("the runtime and data directories should be created");

    // Simulate a daemon that won the instance lock but has not bound yet.
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(layout.instance_lock_path())
        .expect("the instance lock should open");
    lock.try_lock()
        .expect("the test should take the instance lock");

    let mut child = version_command(&layout)
        .spawn()
        .expect("tessik CLI should start");

    let started = Instant::now();
    let mut saw_refusal = false;
    while started.elapsed() < PROGRESS_TIMEOUT {
        let log = fs::read_to_string(layout.daemon_log_path()).unwrap_or_default();
        if log.contains("already running") {
            saw_refusal = true;
            break;
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    assert!(
        saw_refusal,
        "the spawned tessikd should refuse the held instance lock; log: {:?}",
        fs::read_to_string(layout.daemon_log_path()).ok()
    );

    // The winner has not started yet, so an exit now proves the client gave
    // up instead of continuing to poll after the benign exit 75.
    if let Some(status) = child
        .try_wait()
        .expect("the CLI status should be observable")
    {
        panic!(
            "the client exited with {status} before the winner started; it must keep polling \
             after the benign exit 75"
        );
    }

    drop(lock);
    let daemon = TestDaemon::spawn_at(layout.clone())
        .await
        .expect("the winner daemon should start after the lock is released");

    let output = child
        .wait_with_output()
        .await
        .expect("tessik CLI should be waitable");
    assert_version_output(&output, "client polling past exit 75");

    daemon
        .shutdown()
        .await
        .expect("the winner daemon should shut down cleanly");
}
