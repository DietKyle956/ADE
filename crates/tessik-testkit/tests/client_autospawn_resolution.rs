//! Black-box tests for the client auto-spawn binary resolution and deadline.
//!
//! The library test drives [`connect_or_spawn`] against a fake daemon script
//! that never listens, and observes the deadline diagnostic plus the files the
//! spawner created. The process tests drive the real `tessik` CLI and assert
//! only what an operator can see: exit status, stderr fragments, the contents
//! of the spawned daemon's log, and the files that were or were not created.
//! Every process runs through [`TestCommand`] or an explicitly cleared
//! environment; the test process environment is never read or mutated.

use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tessik_protocol::{ErrorCode, ResolvedPaths, SpawnOptions, connect_or_spawn};
use tessik_testkit::{DaemonLayout, TestCommand, binary};

/// How long cleanup and reaping checks may take.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Marker the wrapper scripts write to the daemon log's stderr.
const EXPLICIT_MARKER: &str = "explicit-daemon-bin-wins";
/// Marker the environment wrapper writes to the daemon log's stderr.
const ENVIRONMENT_MARKER: &str = "environment-daemon-bin-wins";

/// Returns the permission bits of `path`, refusing to follow a symlink.
fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path)
        .unwrap_or_else(|error| panic!("failed to stat {}: {error}", path.display()))
        .permissions()
        .mode()
        & 0o777
}

/// Asserts `path` is a regular file with exactly `expected` permission bits.
fn assert_file_mode(path: &Path, expected: u32) {
    assert!(path.is_file(), "{} should be a file", path.display());
    assert_eq!(
        mode(path),
        expected,
        "{} should have mode {expected:o}",
        path.display()
    );
}

/// Renders captured bytes for assertion messages.
fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Marks `path` executable for the current user.
fn make_executable(path: &Path) {
    if let Err(error) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)) {
        panic!("failed to chmod {}: {error}", path.display());
    }
}

/// Writes an executable shell script at `path`.
fn write_executable(path: &Path, body: &str) {
    if let Err(error) = std::fs::write(path, body) {
        panic!("failed to write {}: {error}", path.display());
    }
    make_executable(path);
}

/// Copies `source` to `destination` and marks it executable.
fn copy_executable(source: &Path, destination: &Path) {
    if let Err(error) = std::fs::copy(source, destination) {
        panic!(
            "failed to copy {} to {}: {error}",
            source.display(),
            destination.display()
        );
    }
    make_executable(destination);
}

/// Quotes `path` for a POSIX shell command line.
fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

/// Reports whether `pid` names a process, counting an unreaped zombie.
fn process_exists(pid: u32) -> bool {
    let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// Reads a pid file, returning `None` when it is absent or malformed.
fn read_pid(path: &Path) -> Option<u32> {
    let text = std::fs::read_to_string(path).ok()?;
    text.trim().parse::<u32>().ok()
}

/// Finds a live process whose command line names `script`.
fn find_fake_pid(script: &Path) -> Option<u32> {
    let needle = script.as_os_str().as_bytes();
    for entry in std::fs::read_dir("/proc").ok()? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        if cmdline.windows(needle.len()).any(|window| window == needle) {
            return Some(pid);
        }
    }
    None
}

/// Kills the fake daemon the spawn test started, even on an assertion failure.
struct FakeDaemon {
    /// The pid of the fake daemon process.
    pid: u32,
}

impl FakeDaemon {
    /// Finds the process whose command line keeps `script`, panicking if absent.
    fn find(script: &Path) -> Self {
        let display = script.display();
        let Some(pid) = find_fake_pid(script) else {
            panic!("no process keeps {display} in its command line");
        };
        Self { pid }
    }

    /// The pid of the fake daemon.
    fn pid(&self) -> u32 {
        self.pid
    }
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        if process_exists(self.pid) {
            // SAFETY: the pid named a process in this test; a gone or reused
            // pid makes the signal fail harmlessly.
            let _ = unsafe { libc::kill(self.pid as libc::pid_t, libc::SIGKILL) };
        }
    }
}

/// A temporary root that stops the daemon it holds before removing the tree.
///
/// The daemon is started by the CLI, so the only handle is its pid file. Drop
/// signals it with SIGTERM, waits for the socket to disappear, then escalates
/// to SIGKILL and waits for the process to be reaped. The `TempDir` is removed
/// only after that, so the tree never disappears under a live daemon.
struct SpawnedRoot {
    /// The layout derived from the root, used to find the pid file and socket.
    layout: DaemonLayout,
    /// The root itself, removed only after the daemon is gone.
    dir: TempDir,
}

impl SpawnedRoot {
    /// Creates a root whose `runtime/` and `data/` the CLI will create.
    fn new(dir: TempDir) -> Self {
        let layout = DaemonLayout::from_root(dir.path());
        Self { layout, dir }
    }

    /// The temporary root that holds the runtime and data directories.
    fn path(&self) -> &Path {
        self.dir.path()
    }

    /// The daemon layout derived from the root.
    fn layout(&self) -> &DaemonLayout {
        &self.layout
    }
}

impl Drop for SpawnedRoot {
    fn drop(&mut self) {
        let mut pid = read_pid(&self.layout.pid_file_path());
        if pid.is_none() && self.layout.socket_path().exists() {
            // The daemon publishes its pid before binding the socket, so a
            // still-missing pid file means it is either exiting or never
            // started; give the publication a moment to land.
            let deadline = Instant::now() + Duration::from_secs(1);
            while pid.is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
                pid = read_pid(&self.layout.pid_file_path());
            }
        }
        let Some(pid) = pid else { return };

        // SAFETY: the pid was just read from the daemon's own pid file; a
        // stale pid only makes the signal fail with ESRCH.
        if unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) } != 0 {
            return;
        }

        let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        while self.layout.socket_path().exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }

        if process_exists(pid) {
            // SAFETY: same pid as the SIGTERM above; a gone pid is harmless.
            let _ = unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        }
        let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        while process_exists(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Builds a `tessik version` invocation with explicit socket and data flags.
fn version_command(program: &Path, root: &Path, daemon_bin: Option<&Path>) -> TestCommand {
    let mut command = TestCommand::from_path(program)
        .arg("--socket")
        .arg(root.join("runtime/tessikd.sock"))
        .arg("--data-dir")
        .arg(root.join("data"));
    if let Some(daemon_bin) = daemon_bin {
        command = command.arg("--daemon-bin").arg(daemon_bin);
    }
    command.arg("version")
}

/// Reads the daemon log, failing with the path in the message.
fn read_daemon_log(root: &SpawnedRoot) -> String {
    let path = root.layout().daemon_log_path();
    match std::fs::read_to_string(&path) {
        Ok(log) => log,
        Err(error) => panic!("failed to read {}: {error}", path.display()),
    }
}

#[tokio::test]
async fn spawn_deadline_names_the_spawn_lock() {
    let root = tempfile::tempdir().expect("temporary root should be created");
    let layout = DaemonLayout::from_root(root.path());
    let paths = ResolvedPaths {
        socket: layout.socket_path().to_path_buf(),
        runtime_dir: layout.runtime_dir().to_path_buf(),
        data_dir: layout.data_dir().to_path_buf(),
        owns_runtime_dir: true,
        owns_data_dir: true,
    };

    let script = root.path().join("fake-tessikd.sh");
    // A literal `exec sleep 30 "$0"` makes GNU sleep reject the script path as
    // a time interval, so the fake re-executes sleep with the script path as
    // argv[0]: the command line keeps the path and the process outlives the
    // deadline. The kernel shebang line supplies `$0` unchanged.
    write_executable(&script, "#!/bin/bash\nexec -a \"$0\" sleep 30\n");

    let error = connect_or_spawn(
        &paths,
        &SpawnOptions {
            daemon_bin: Some(script.clone()),
            deadline: Duration::from_millis(300),
        },
    )
    .await
    .expect_err("a fake daemon that never listens must hit the deadline");

    // Kill on panic before touching assertions, so a failure cannot leak the
    // fake process.
    let fake = FakeDaemon::find(&script);

    assert_eq!(
        error.code,
        ErrorCode::DaemonUnavailable,
        "deadline should report daemon_unavailable: {error}"
    );
    let lock = layout.spawn_lock_path();
    assert!(
        error.message.contains(&lock.display().to_string()),
        "deadline error should name the spawn lock {}; got: {}",
        lock.display(),
        error.message
    );

    assert_eq!(
        mode(&paths.runtime_dir),
        0o700,
        "spawner should create the runtime directory owner-only"
    );
    assert_eq!(
        mode(&paths.data_dir),
        0o700,
        "spawner should create the data directory owner-only"
    );
    assert_file_mode(&lock, 0o600);
    assert_file_mode(&layout.daemon_log_path(), 0o600);

    let pid = fake.pid();
    // SAFETY: the pid belongs to the fake daemon this test located in /proc.
    assert_eq!(
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) },
        0,
        "failed to SIGKILL the fake daemon pid {pid}"
    );
    let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
    while process_exists(pid) {
        assert!(
            Instant::now() < deadline,
            "fake daemon pid {pid} survived SIGKILL for {SHUTDOWN_TIMEOUT:?}; it was not reaped"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn missing_daemon_binary_reports_the_remedy() {
    let root = tempfile::tempdir().expect("temporary root should be created");
    let layout = DaemonLayout::from_root(root.path());
    let missing = root.path().join("nope/tessikd");

    let output = TestCommand::binary("tessik")
        .expect("tessik CLI should be built")
        .arg("--socket")
        .arg(layout.socket_path())
        .arg("--data-dir")
        .arg(layout.data_dir())
        .arg("version")
        .env("TESSIKD_BIN", &missing)
        .output()
        .expect("tessik CLI should run");

    assert!(
        !output.status.success(),
        "an explicit missing TESSIKD_BIN must fail, not spawn; status: {}",
        output.status
    );
    let stderr = text(&output.stderr);
    for fragment in [
        "daemon_unavailable",
        "tessikd binary not found",
        "TESSIKD_BIN",
        "--daemon-bin",
        "PATH",
    ] {
        assert!(
            stderr.contains(fragment),
            "stderr should mention {fragment:?}; got: {stderr}"
        );
    }
    assert!(
        !layout.socket_path().exists(),
        "no daemon should have been spawned at {}",
        layout.socket_path().display()
    );
    assert!(
        !layout.pid_file_path().exists(),
        "no daemon should have published a pid at {}",
        layout.pid_file_path().display()
    );
}

#[tokio::test]
async fn explicit_daemon_bin_wins_over_the_environment() {
    let dir = tempfile::tempdir().expect("temporary root should be created");
    let root = SpawnedRoot::new(dir);
    let real_daemon = binary("tessikd").expect("tessikd daemon should be built");
    let cli_binary = binary("tessik").expect("tessik CLI should be built");
    let wrapper = root.path().join("explicit-wrapper");
    write_executable(
        &wrapper,
        &format!(
            "#!/bin/sh\necho {EXPLICIT_MARKER} >&2\nexec {} \"$@\"\n",
            shell_quote(&real_daemon)
        ),
    );

    let output = version_command(&cli_binary, root.path(), Some(&wrapper))
        .env("TESSIKD_BIN", root.path().join("nope/tessikd"))
        .output()
        .expect("tessik CLI should run");

    assert!(
        output.status.success(),
        "`--daemon-bin` should win over a broken TESSIKD_BIN; stderr: {}",
        text(&output.stderr)
    );
    assert!(
        text(&output.stdout).contains("contract "),
        "successful version output should report the contract; got: {}",
        text(&output.stdout)
    );
    let log = read_daemon_log(&root);
    assert!(
        log.contains(EXPLICIT_MARKER),
        "the daemon log should record the wrapper marker; got: {log}"
    );
}

#[tokio::test]
async fn environment_override_wins_over_the_sibling() {
    let dir = tempfile::tempdir().expect("temporary root should be created");
    let root = SpawnedRoot::new(dir);
    let real_daemon = binary("tessikd").expect("tessikd daemon should be built");
    let cli_binary = binary("tessik").expect("tessik CLI should be built");
    let wrapper = root.path().join("environment-wrapper");
    write_executable(
        &wrapper,
        &format!(
            "#!/bin/sh\necho {ENVIRONMENT_MARKER} >&2\nexec {} \"$@\"\n",
            shell_quote(&real_daemon)
        ),
    );

    let output = version_command(&cli_binary, root.path(), None)
        .env("TESSIKD_BIN", &wrapper)
        .output()
        .expect("tessik CLI should run");

    assert!(
        output.status.success(),
        "TESSIKD_BIN should be used when no flag is given; stderr: {}",
        text(&output.stderr)
    );
    let log = read_daemon_log(&root);
    assert!(
        log.contains(ENVIRONMENT_MARKER),
        "the daemon log should record the wrapper marker; got: {log}"
    );
}

#[tokio::test]
async fn sibling_binary_is_used_without_an_override() {
    let dir = tempfile::tempdir().expect("temporary root should be created");
    let root = SpawnedRoot::new(dir);
    let cli_binary = binary("tessik").expect("tessik CLI should be built");

    let output = version_command(&cli_binary, root.path(), None)
        .output()
        .expect("tessik CLI should run");

    assert!(
        output.status.success(),
        "the tessikd sibling of the CLI should be spawned; stderr: {}",
        text(&output.stderr)
    );
    assert!(
        root.layout().daemon_log_path().is_file(),
        "the spawned daemon should have written {}",
        root.layout().daemon_log_path().display()
    );
}

#[tokio::test]
async fn no_daemon_binary_anywhere_reports_the_remedy() {
    let root = tempfile::tempdir().expect("temporary root should be created");
    let layout = DaemonLayout::from_root(root.path());
    let cli_binary = binary("tessik").expect("tessik CLI should be built");
    let bin_dir = root.path().join("bin");
    let path_dir = root.path().join("pathdir");
    std::fs::create_dir_all(&bin_dir).expect("bin directory should be created");
    std::fs::create_dir_all(&path_dir).expect("PATH directory should be created");

    let cli = bin_dir.join("tessik");
    copy_executable(&cli_binary, &cli);
    assert!(
        !bin_dir.join("tessikd").exists(),
        "the copied CLI must have no sibling daemon, or the PATH fallback is not exhausted"
    );
    assert!(
        std::fs::read_dir(&path_dir)
            .expect("PATH directory should be readable")
            .next()
            .is_none(),
        "the PATH directory must be empty so no candidate is found"
    );

    let output = version_command(&cli, root.path(), None)
        .env("PATH", &path_dir)
        .output()
        .expect("tessik CLI should run");

    assert!(
        !output.status.success(),
        "a client with no daemon binary anywhere must fail, not spawn; status: {}",
        output.status
    );
    let stderr = text(&output.stderr);
    for fragment in [
        "daemon_unavailable",
        "tessikd binary not found",
        "TESSIKD_BIN",
        "--daemon-bin",
        "PATH",
    ] {
        assert!(
            stderr.contains(fragment),
            "stderr should mention {fragment:?}; got: {stderr}"
        );
    }
    assert!(
        !layout.socket_path().exists(),
        "no daemon should have been spawned at {}",
        layout.socket_path().display()
    );
    assert!(
        !layout.pid_file_path().exists(),
        "no daemon should have published a pid at {}",
        layout.pid_file_path().display()
    );
}

#[tokio::test]
async fn path_is_used_when_no_sibling_exists() {
    let dir = tempfile::tempdir().expect("temporary root should be created");
    let root = SpawnedRoot::new(dir);
    let cli_binary = binary("tessik").expect("tessik CLI should be built");
    let daemon_binary = binary("tessikd").expect("tessikd daemon should be built");
    let bin_dir = root.path().join("bin");
    let path_dir = root.path().join("pathdir");
    std::fs::create_dir_all(&bin_dir).expect("bin directory should be created");
    std::fs::create_dir_all(&path_dir).expect("PATH directory should be created");

    let cli = bin_dir.join("tessik");
    let daemon = path_dir.join("tessikd");
    copy_executable(&cli_binary, &cli);
    copy_executable(&daemon_binary, &daemon);
    assert!(
        !bin_dir.join("tessikd").exists(),
        "the copied CLI must have no sibling daemon, or the PATH fallback is not exercised"
    );

    let output = version_command(&cli, root.path(), None)
        .env("PATH", &path_dir)
        .output()
        .expect("tessik CLI should run");

    assert!(
        output.status.success(),
        "the daemon should be found on PATH; stderr: {}",
        text(&output.stderr)
    );
    assert!(
        root.layout().daemon_log_path().is_file(),
        "the spawned daemon should have written {}",
        root.layout().daemon_log_path().display()
    );
}
