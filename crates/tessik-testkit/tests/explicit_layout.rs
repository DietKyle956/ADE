//! Black-box tests for spawning a daemon at a caller-chosen layout.
//!
//! Every test here builds its own `tempfile::tempdir()` root and asks the
//! daemon to live inside it with [`DaemonLayout::explicit`], so the default
//! testkit tempdir mode is never involved. The assertions only observe what an
//! operator can see: the socket and data paths the daemon reports, the files
//! on disk, the negotiated contract version over the real Unix socket, and the
//! process table after shutdown, drop, or a panic.

use std::ffi::OsStr;
use std::io;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;

use tempfile::tempdir;
use tessik_protocol::Client;
use tessik_testkit::{DaemonLayout, TestDaemon};

/// Asserts `pid` no longer names a live process.
///
/// Signal 0 performs no permission or delivery check beyond pid validity, so
/// `-1` with `ESRCH` means the process is gone rather than merely unsignalable.
fn assert_process_gone(pid: u32, context: &str) {
    // SAFETY: signal 0 sends nothing; it only reports whether the pid exists.
    // `pid` was a live child of this test process, so it is a valid argument.
    let probe = unsafe { libc::kill(pid as libc::pid_t, 0) };
    let probe_error = io::Error::last_os_error();
    assert_eq!(
        probe, -1,
        "{context}: daemon pid {pid} should be gone, but signal 0 succeeded"
    );
    assert_eq!(
        probe_error.raw_os_error(),
        Some(libc::ESRCH),
        "{context}: expected ESRCH for daemon pid {pid}, got {probe_error}"
    );
}

/// Builds the explicit layout a test wants inside `root`.
fn layout_for(root: &std::path::Path) -> DaemonLayout {
    DaemonLayout::explicit(root.join("run/tessikd.sock"), root.join("state"))
}

/// Connects the typed client and asserts the literal contract semver.
async fn handshake(socket: &std::path::Path) -> Client {
    let client = Client::connect(socket).await.unwrap_or_else(|error| {
        panic!(
            "typed client should handshake over {}: {error}",
            socket.display()
        )
    });
    assert_eq!(
        client.version().semver,
        "0.1.0",
        "client attached to {} should negotiate the literal contract semver",
        socket.display()
    );
    client
}

#[tokio::test]
async fn explicit_layout_spawns_at_caller_paths_and_keeps_root_after_shutdown() {
    let root = tempdir().expect("test root should be created");
    let layout = layout_for(root.path());

    let daemon = TestDaemon::spawn_at(layout.clone())
        .await
        .expect("daemon should become ready at the explicit layout");
    let stderr = daemon.stderr().await;

    assert_eq!(
        daemon.socket_path(),
        layout.socket_path(),
        "daemon should listen at the caller's socket path {}, not {}; stderr:\n{stderr}",
        layout.socket_path().display(),
        daemon.socket_path().display()
    );
    // A Unix socket is an `S_IFSOCK` inode, so `Path::is_file()` is false even
    // while the daemon listens; check that the socket itself exists on disk.
    let socket_file_type =
        std::fs::symlink_metadata(layout.socket_path()).map(|metadata| metadata.file_type());
    assert!(
        socket_file_type.is_ok_and(|file_type| file_type.is_socket()),
        "socket {} should exist as a Unix socket after readiness; stderr:\n{stderr}",
        layout.socket_path().display()
    );
    assert_eq!(
        daemon.data_dir(),
        layout.data_dir(),
        "daemon data dir should be the caller's {}, not {}; stderr:\n{stderr}",
        layout.data_dir().display(),
        daemon.data_dir().display()
    );
    assert!(
        layout.data_dir().is_dir(),
        "data dir {} should exist after readiness; stderr:\n{stderr}",
        layout.data_dir().display()
    );

    let socket = layout.socket_path().to_path_buf();
    let data_dir = layout.data_dir().to_path_buf();
    let root_path = root.path().to_path_buf();

    let client = handshake(&socket).await;
    client.close().await.expect("client should close cleanly");

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly at the explicit layout");

    assert!(
        !socket.exists(),
        "socket {} should be removed after a clean shutdown",
        socket.display()
    );
    assert!(
        data_dir.is_dir(),
        "data dir {} should survive a clean shutdown at a caller root",
        data_dir.display()
    );
    assert!(
        root_path.is_dir(),
        "caller root {} should survive a clean shutdown",
        root_path.display()
    );
}

#[tokio::test]
async fn explicit_layout_drop_reaps_daemon_and_leaves_caller_root() {
    let root = tempdir().expect("test root should be created");
    let layout = layout_for(root.path());

    let daemon = TestDaemon::spawn_at(layout.clone())
        .await
        .expect("daemon should become ready at the explicit layout");
    let pid = daemon.pid();
    let socket = daemon.socket_path().to_path_buf();
    let data_dir = daemon.data_dir().to_path_buf();
    let root_path = root.path().to_path_buf();

    assert_eq!(
        socket.as_path(),
        layout.socket_path(),
        "the dropped daemon should have been spawned at the caller's socket"
    );

    drop(daemon);

    // Drop uses SIGKILL, so the child must be reaped synchronously even though
    // the caller's directories are deliberately left in place.
    assert_process_gone(pid, "dropped daemon");
    assert!(
        data_dir.is_dir(),
        "data dir {} should survive Drop at a caller root",
        data_dir.display()
    );
    assert!(
        root_path.is_dir(),
        "caller root {} should survive Drop",
        root_path.display()
    );
}

#[tokio::test]
async fn hard_kill_reports_sigkill_and_leaves_socket_for_stale_socket_tests() {
    let root = tempdir().expect("test root should be created");
    let layout = layout_for(root.path());

    let daemon = TestDaemon::spawn_at(layout.clone())
        .await
        .expect("daemon should become ready at the explicit layout");
    let pid = daemon.pid();
    let socket = daemon.socket_path().to_path_buf();

    let status = daemon
        .hard_kill()
        .await
        .expect("hard_kill should reap the daemon and report its exit status");

    assert_eq!(
        status.signal(),
        Some(libc::SIGKILL),
        "hard_kill should terminate daemon pid {pid} with SIGKILL, got {status}"
    );
    assert!(
        socket.exists(),
        "hard_kill must leave stale socket {} in place for stale-socket tests",
        socket.display()
    );
    assert_process_gone(pid, "hard-killed daemon");
}

#[tokio::test]
async fn explicit_layout_paths_are_reusable_after_clean_shutdown() {
    let root = tempdir().expect("test root should be created");
    let layout = layout_for(root.path());

    let daemon = TestDaemon::spawn_at(layout.clone())
        .await
        .expect("first daemon should become ready at the explicit layout");
    let client = handshake(daemon.socket_path()).await;
    client
        .close()
        .await
        .expect("first client should close cleanly");
    daemon
        .shutdown()
        .await
        .expect("first daemon should shut down cleanly");

    let daemon = TestDaemon::spawn_at(layout.clone())
        .await
        .expect("second daemon should become ready once the clean shutdown freed the paths");
    assert_eq!(
        daemon.socket_path(),
        layout.socket_path(),
        "second daemon should reuse the caller's socket path"
    );
    assert_eq!(
        daemon.data_dir(),
        layout.data_dir(),
        "second daemon should reuse the caller's data dir"
    );

    let client = handshake(daemon.socket_path()).await;
    client
        .close()
        .await
        .expect("second client should close cleanly");
    daemon
        .shutdown()
        .await
        .expect("second daemon should shut down cleanly");
}

#[tokio::test]
async fn accessors_name_lock_pid_and_spawn_lock_files() {
    let root = tempdir().expect("test root should be created");
    let layout = layout_for(root.path());

    let daemon = TestDaemon::spawn_at(layout.clone())
        .await
        .expect("daemon should become ready at the explicit layout");
    let stderr = daemon.stderr().await;
    let runtime_dir = daemon.runtime_dir().to_path_buf();

    // These literal names are the independent spec; the protocol constants
    // must agree with them.
    assert_eq!(
        daemon.instance_lock_path().parent(),
        Some(runtime_dir.as_path()),
        "instance lock should live in runtime dir {}; stderr:\n{stderr}",
        runtime_dir.display()
    );
    assert_eq!(
        daemon.instance_lock_path().file_name(),
        Some(OsStr::new("tessikd.lock")),
        "instance lock should be named tessikd.lock, got {}",
        daemon.instance_lock_path().display()
    );

    assert_eq!(
        daemon.pid_file_path().parent(),
        Some(runtime_dir.as_path()),
        "pid file should live in runtime dir {}; stderr:\n{stderr}",
        runtime_dir.display()
    );
    assert_eq!(
        daemon.pid_file_path().file_name(),
        Some(OsStr::new("tessikd.pid")),
        "pid file should be named tessikd.pid, got {}",
        daemon.pid_file_path().display()
    );

    assert_eq!(
        daemon.spawn_lock_path().parent(),
        Some(runtime_dir.as_path()),
        "spawn lock should live in runtime dir {}; stderr:\n{stderr}",
        runtime_dir.display()
    );
    assert_eq!(
        daemon.spawn_lock_path().file_name(),
        Some(OsStr::new("tessikd.spawn.lock")),
        "spawn lock should be named tessikd.spawn.lock, got {}",
        daemon.spawn_lock_path().display()
    );

    assert_eq!(
        daemon.runtime_dir(),
        daemon
            .socket_path()
            .parent()
            .expect("the caller's socket should have a parent runtime dir"),
        "runtime dir should be the socket's parent directory"
    );
}

/// What the panicking thread reports about the daemon it started.
struct StartedDaemon {
    pid: u32,
    root: PathBuf,
}

#[test]
fn panic_with_explicit_layout_leaves_no_daemon_process() {
    let root = tempdir().expect("test root should be created");
    let root_path = root.path().to_path_buf();
    let layout = layout_for(root.path());

    let (started_tx, started_rx) = mpsc::channel();

    let thread = thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime should build");
        runtime.block_on(async move {
            let daemon = TestDaemon::spawn_at(layout)
                .await
                .expect("daemon should become ready at the explicit layout");
            started_tx
                .send(StartedDaemon {
                    pid: daemon.pid(),
                    root: root_path,
                })
                .expect("test thread should still be listening");
            panic!("intentional panic while the explicit-layout daemon guard is live");
        });
    });

    let started = started_rx
        .recv()
        .expect("spawning thread should report the daemon it started");

    let join_result = thread.join();
    assert!(
        join_result.is_err(),
        "the spawning thread should have panicked so the daemon guard ran"
    );

    assert_process_gone(started.pid, "daemon from the panicking thread");
    assert!(
        started.root.is_dir(),
        "caller root {} should survive the panic; the guard must not remove caller paths",
        started.root.display()
    );
}
