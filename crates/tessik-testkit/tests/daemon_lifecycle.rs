//! Black-box tests for the `tessikd` single-instance lifecycle.
//!
//! Every assertion here observes the process/filesystem seam an operator can
//! see: the exit status and stderr of a `tessikd` invocation, whether a Unix
//! socket accepts a typed handshake, and the `tessikd.sock`, `tessikd.lock`,
//! and `tessikd.pid` files inside the runtime directory. No daemon internals
//! are imported; the 75 exit code is an independent specification literal.

use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Output;
use std::time::Duration;

use tempfile::tempdir;
use tessik_testkit::{DaemonLayout, TestCommand, TestDaemon};

/// How long an invocation that is expected to exit may take before the test
/// kills it. Every such process exits on its own; the bound only turns a hang
/// into a failure instead of an indefinitely blocked test.
const EXPECTED_EXIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Runs `tessikd` at `layout`'s explicit socket and data paths and captures its
/// output, killing it if it does not exit within [`EXPECTED_EXIT_TIMEOUT`].
fn run_daemon_at(layout: &DaemonLayout) -> Output {
    TestCommand::binary("tessikd")
        .expect("tessikd binary should be built next to the test executable")
        .arg("--socket")
        .arg(layout.socket_path())
        .arg("--data-dir")
        .arg(layout.data_dir())
        .output_within(EXPECTED_EXIT_TIMEOUT)
        .expect("tessikd should exit on its own instead of hanging")
}

/// Permission bits (no file-type bits) of `path`.
fn mode_of(path: &Path) -> u32 {
    std::fs::metadata(path)
        .unwrap_or_else(|error| panic!("{} should exist: {error}", path.display()))
        .permissions()
        .mode()
        & 0o777
}

/// Trims the pid file at `path` and parses it as a decimal process id.
fn read_pid_file(path: &Path) -> u32 {
    let raw = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("pid file {} should exist: {error}", path.display()));
    raw.trim().parse().unwrap_or_else(|error| {
        panic!(
            "pid file {} should hold a decimal pid, found {:?}: {error}",
            path.display(),
            raw
        )
    })
}

/// Connects the typed client to `daemon` and asserts it still answers the
/// contract handshake, proving the daemon is serving rather than merely alive.
async fn assert_serving(daemon: &TestDaemon, context: &str) {
    let client = daemon.connect().await.unwrap_or_else(|error| {
        panic!(
            "{context}: typed client should handshake over {}: {error}",
            daemon.socket_path().display()
        )
    });
    assert_eq!(
        client.version().semver,
        "0.1.0",
        "{context}: client attached to {} should negotiate the literal contract semver",
        daemon.socket_path().display()
    );
    client.close().await;
}

/// Opens the instance lock file for advisory locking.
fn open_instance_lock(path: &Path) -> std::fs::File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap_or_else(|error| {
            panic!(
                "instance lock {} should be openable while a daemon owns it: {error}",
                path.display()
            )
        })
}

#[tokio::test]
async fn second_daemon_exits_75_and_first_keeps_serving() {
    let root = tempdir().expect("test root should be created");
    let layout = DaemonLayout::from_root(root.path());
    layout
        .create_owned_dirs()
        .expect("the caller should be able to create the runtime and data dirs");

    let daemon = TestDaemon::spawn_at(layout.clone())
        .await
        .expect("the first daemon should become ready at the caller layout");

    let output = run_daemon_at(&layout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(75),
        "a second daemon on the same paths should exit with the single-instance code 75, \
         got {:?} (stderr: {stderr:?})",
        output.status
    );
    assert!(
        !stderr.trim().is_empty(),
        "a refused second daemon should explain itself on stderr"
    );
    let socket_text = layout.socket_path().display().to_string();
    assert!(
        stderr.contains(&socket_text) || stderr.to_lowercase().contains("already running"),
        "second-daemon stderr should name the socket path {socket_text:?} or say the daemon is \
         already running, got {stderr:?}"
    );

    let pid_path = layout.pid_file_path();
    assert_eq!(
        read_pid_file(&pid_path),
        daemon.pid(),
        "the refused second daemon should leave the first daemon's pid file {} naming pid {}",
        pid_path.display(),
        daemon.pid()
    );

    assert_serving(&daemon, "first daemon after the refused second spawn").await;

    daemon
        .shutdown()
        .await
        .expect("the first daemon should still shut down cleanly");
}

#[tokio::test]
async fn pid_file_is_owner_only_and_names_running_daemon() {
    let root = tempdir().expect("test root should be created");
    let layout = DaemonLayout::from_root(root.path());
    layout
        .create_owned_dirs()
        .expect("the caller should be able to create the runtime and data dirs");

    let daemon = TestDaemon::spawn_at(layout.clone())
        .await
        .expect("daemon should become ready at the caller layout");

    let pid_path = layout.pid_file_path();
    assert!(
        pid_path.is_file(),
        "a running daemon should publish its pid at {}",
        pid_path.display()
    );
    assert_eq!(
        mode_of(&pid_path),
        0o600,
        "pid file {} should be owner-only (0600)",
        pid_path.display()
    );
    assert_eq!(
        read_pid_file(&pid_path),
        daemon.pid(),
        "pid file {} should name the running daemon pid {} (stderr: {})",
        pid_path.display(),
        daemon.pid(),
        daemon.stderr().await
    );

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn clean_shutdown_removes_socket_and_pid_file() {
    let root = tempdir().expect("test root should be created");
    let layout = DaemonLayout::from_root(root.path());
    layout
        .create_owned_dirs()
        .expect("the caller should be able to create the runtime and data dirs");

    let daemon = TestDaemon::spawn_at(layout.clone())
        .await
        .expect("daemon should become ready at the caller layout");
    assert!(
        layout.socket_path().exists(),
        "socket {} should exist while the daemon runs",
        layout.socket_path().display()
    );
    assert!(
        layout.pid_file_path().is_file(),
        "pid file {} should exist while the daemon runs",
        layout.pid_file_path().display()
    );

    let socket = layout.socket_path().to_path_buf();
    let pid_file = layout.pid_file_path().to_path_buf();
    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");

    assert!(
        !socket.exists(),
        "a clean shutdown should remove socket {}",
        socket.display()
    );
    assert!(
        !pid_file.exists(),
        "a clean shutdown should remove pid file {}",
        pid_file.display()
    );

    let restarted = TestDaemon::spawn_at(layout.clone())
        .await
        .unwrap_or_else(|error| {
            panic!(
                "a daemon should become ready immediately after a clean shutdown on the same \
                 paths ({}): {error}",
                layout.socket_path().display()
            )
        });
    assert_serving(&restarted, "daemon restarted after a clean shutdown").await;
    assert_eq!(
        read_pid_file(&layout.pid_file_path()),
        restarted.pid(),
        "the restarted daemon should republish its own pid {} in the pid file",
        restarted.pid()
    );

    restarted
        .shutdown()
        .await
        .expect("the restarted daemon should shut down cleanly");
}

#[tokio::test]
async fn stale_socket_and_pid_from_sigkill_are_recovered() {
    let root = tempdir().expect("test root should be created");
    let layout = DaemonLayout::from_root(root.path());
    layout
        .create_owned_dirs()
        .expect("the caller should be able to create the runtime and data dirs");

    let daemon = TestDaemon::spawn_at(layout.clone())
        .await
        .expect("daemon should become ready at the caller layout");
    let killed_pid = daemon.pid();

    let status = daemon
        .hard_kill()
        .await
        .expect("SIGKILL should terminate the daemon");
    assert_eq!(
        status.signal(),
        Some(libc::SIGKILL),
        "hard_kill should report SIGKILL, got {status}"
    );

    assert!(
        layout.socket_path().exists(),
        "SIGKILL should leave the stale socket {} on disk for recovery",
        layout.socket_path().display()
    );
    assert!(
        layout.pid_file_path().is_file(),
        "SIGKILL should leave the stale pid file {} on disk for recovery",
        layout.pid_file_path().display()
    );
    assert_eq!(
        read_pid_file(&layout.pid_file_path()),
        killed_pid,
        "the stale pid file should still name the killed daemon pid {killed_pid}"
    );

    let fresh = TestDaemon::spawn_at(layout.clone())
        .await
        .unwrap_or_else(|error| {
            panic!(
                "a new daemon should recover the stale socket {} and become ready: {error}",
                layout.socket_path().display()
            )
        });
    assert_serving(&fresh, "recovered daemon over the stale socket").await;
    assert_eq!(
        read_pid_file(&layout.pid_file_path()),
        fresh.pid(),
        "the recovered daemon should republish its own pid {} in the pid file, replacing {killed_pid}",
        fresh.pid()
    );

    fresh
        .shutdown()
        .await
        .expect("recovered daemon should shut down cleanly");
}

#[tokio::test]
async fn non_socket_at_socket_path_is_reported_and_preserved() {
    let root = tempdir().expect("test root should be created");
    let layout = DaemonLayout::from_root(root.path());
    layout
        .create_owned_dirs()
        .expect("the caller should be able to create the runtime and data dirs");
    let payload = b"not a unix socket\n";
    std::fs::write(layout.socket_path(), payload)
        .expect("the test should be able to plant a regular file at the socket path");

    let output = run_daemon_at(&layout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let code = output.status.code();
    assert!(
        !output.status.success(),
        "tessikd should fail when its socket path holds a regular file, got {:?} (stderr: {stderr:?})",
        output.status
    );
    assert_ne!(
        code,
        Some(75),
        "a non-socket at the socket path is a startup fault, not the single-instance exit 75 \
         (stderr: {stderr:?})"
    );
    let socket_text = layout.socket_path().display().to_string();
    assert!(
        stderr.contains(&socket_text),
        "startup stderr should name the offending socket path {socket_text:?}, got {stderr:?}"
    );

    let contents = std::fs::read(layout.socket_path()).unwrap_or_else(|error| {
        panic!(
            "the regular file at {} should be preserved, but it could not be read: {error}",
            layout.socket_path().display()
        )
    });
    assert_eq!(
        contents,
        payload,
        "the regular file at {} should be left byte-for-byte unchanged",
        layout.socket_path().display()
    );
}

#[tokio::test]
async fn live_listener_at_socket_path_is_reported_and_preserved() {
    let root = tempdir().expect("test root should be created");
    let layout = DaemonLayout::from_root(root.path());
    layout
        .create_owned_dirs()
        .expect("the caller should be able to create the runtime and data dirs");
    let listener = UnixListener::bind(layout.socket_path()).unwrap_or_else(|error| {
        panic!(
            "the test should be able to bind its own listener at {}: {error}",
            layout.socket_path().display()
        )
    });

    let output = run_daemon_at(&layout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let code = output.status.code();
    assert!(
        !output.status.success(),
        "tessikd should refuse to start where another process already listens, got {:?} \
         (stderr: {stderr:?})",
        output.status
    );
    assert_ne!(
        code,
        Some(75),
        "a live foreign listener is a startup fault, not the single-instance exit 75 \
         (stderr: {stderr:?})"
    );

    assert!(
        layout.socket_path().exists(),
        "the live listener's socket file {} should be preserved",
        layout.socket_path().display()
    );
    UnixStream::connect(layout.socket_path()).unwrap_or_else(|error| {
        panic!(
            "the pre-existing listener at {} should still accept connections, but connect \
             failed: {error}",
            layout.socket_path().display()
        )
    });
    drop(listener);
}

#[tokio::test]
async fn runtime_files_are_owner_only_with_explicit_paths() {
    let root = tempdir().expect("test root should be created");
    let layout = DaemonLayout::from_root(root.path());
    // Only the tempdir root exists here: neither `root/runtime` nor `root/data`
    // has been created, so the daemon must create both itself.

    let daemon = TestDaemon::spawn_at(layout.clone())
        .await
        .expect("daemon should become ready at the caller layout");
    let stderr = daemon.stderr().await;

    assert_eq!(
        mode_of(layout.runtime_dir()),
        0o700,
        "runtime dir {} should be owner-only (0700); stderr:\n{stderr}",
        layout.runtime_dir().display()
    );
    for (label, path) in [
        ("socket", layout.socket_path().to_path_buf()),
        ("instance lock", layout.instance_lock_path()),
        ("pid file", layout.pid_file_path()),
    ] {
        assert!(
            path.exists(),
            "{label} {} should exist while the daemon runs; stderr:\n{stderr}",
            path.display()
        );
        assert_eq!(
            mode_of(&path),
            0o600,
            "{label} {} should be owner-only (0600); stderr:\n{stderr}",
            path.display()
        );
    }

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn two_daemons_on_different_paths_do_not_interfere() {
    let first_root = tempdir().expect("first test root should be created");
    let second_root = tempdir().expect("second test root should be created");
    let first_layout = DaemonLayout::from_root(first_root.path());
    let second_layout = DaemonLayout::from_root(second_root.path());
    first_layout
        .create_owned_dirs()
        .expect("the caller should be able to create the first runtime and data dirs");
    second_layout
        .create_owned_dirs()
        .expect("the caller should be able to create the second runtime and data dirs");

    let first = TestDaemon::spawn_at(first_layout.clone())
        .await
        .expect("the first daemon should become ready at its own layout");
    let second = TestDaemon::spawn_at(second_layout.clone())
        .await
        .expect("the second daemon should become ready at its own layout");

    assert_serving(&first, "first daemon at the first layout").await;
    assert_serving(&second, "second daemon at the second layout").await;

    assert_eq!(
        read_pid_file(&first_layout.pid_file_path()),
        first.pid(),
        "the first pid file should name the first daemon pid {}",
        first.pid()
    );
    assert_eq!(
        read_pid_file(&second_layout.pid_file_path()),
        second.pid(),
        "the second pid file should name the second daemon pid {}",
        second.pid()
    );
    assert_serving(&first, "first daemon after the second started").await;
    assert_serving(&second, "second daemon while the first runs").await;

    first
        .shutdown()
        .await
        .expect("first daemon should shut down cleanly");
    second
        .shutdown()
        .await
        .expect("second daemon should shut down cleanly");
}

#[tokio::test]
async fn instance_lock_is_held_for_the_process_lifetime() {
    let root = tempdir().expect("test root should be created");
    let layout = DaemonLayout::from_root(root.path());
    layout
        .create_owned_dirs()
        .expect("the caller should be able to create the runtime and data dirs");

    let daemon = TestDaemon::spawn_at(layout.clone())
        .await
        .expect("daemon should become ready at the caller layout");
    let lock_path = layout.instance_lock_path();

    let held = open_instance_lock(&lock_path);
    // SAFETY: `held` owns the descriptor and outlives the call; LOCK_NB never
    // blocks, so the daemon's lifetime is unaffected by the probe.
    let probe = unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    let probe_error = io::Error::last_os_error();
    assert_eq!(
        probe,
        -1,
        "a second exclusive flock on {} should be refused while the daemon owns it",
        lock_path.display()
    );
    assert_eq!(
        probe_error.raw_os_error(),
        Some(libc::EWOULDBLOCK),
        "the refused flock on {} should report EWOULDBLOCK, got {probe_error}",
        lock_path.display()
    );
    drop(held);

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");

    let free = open_instance_lock(&lock_path);
    // SAFETY: `free` owns the descriptor and outlives the call; the daemon is
    // gone, so this lock is uncontended.
    let acquired = unsafe { libc::flock(free.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(
        acquired,
        0,
        "after the daemon exits, flock on {} should succeed, got {}",
        lock_path.display(),
        io::Error::last_os_error()
    );
}
