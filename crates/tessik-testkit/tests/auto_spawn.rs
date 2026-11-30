//! Black-box tests for [`AutoDaemon`], the detached daemon with no `Child` handle.
//!
//! Every test here expects the real `tessikd` binary: the daemon must create
//! owner-only directories, negotiate the contract over its socket, and take
//! its whole temporary root with it when it stops. The panic test reuses the
//! thread-plus-channel pattern from `panic_cleanup.rs` to observe the unwind.

use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;

use tessik_testkit::AutoDaemon;

/// Reports the permission bits of `path`, failing with the path in the message.
fn mode_bits(path: &Path, role: &str, pid: u32) -> u32 {
    let metadata = std::fs::symlink_metadata(path).unwrap_or_else(|error| {
        panic!(
            "{role} {} for daemon pid {pid} should be observable: {error}",
            path.display()
        )
    });
    metadata.permissions().mode() & 0o777
}

/// Asserts `path` has exactly `expected` permission bits.
fn assert_mode(path: &Path, expected: u32, role: &str, pid: u32) {
    let mode = mode_bits(path, role, pid);
    assert_eq!(
        mode,
        expected,
        "{role} {} for daemon pid {pid} has mode {mode:o}, expected {expected:o}",
        path.display()
    );
}

/// Probes a pid with signal 0, returning the raw result and its errno.
fn probe_pid(pid: u32) -> (i32, io::Error) {
    // SAFETY: signal 0 performs no permission or delivery check beyond pid
    // validity; `pid` came from a daemon this test spawned.
    let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
    let error = io::Error::last_os_error();
    (result, error)
}

#[tokio::test]
async fn auto_spawn_creates_owner_only_dirs_and_completes_handshake() {
    let daemon = AutoDaemon::spawn()
        .await
        .expect("detached daemon should become ready");
    let pid = daemon.pid();
    let socket = daemon.socket_path().to_path_buf();
    let runtime_dir = daemon.runtime_dir().to_path_buf();
    let data_dir = daemon.data_dir().to_path_buf();

    assert_mode(&runtime_dir, 0o700, "runtime dir", pid);
    assert_mode(&data_dir, 0o700, "data dir", pid);

    let socket_metadata = std::fs::symlink_metadata(&socket).unwrap_or_else(|error| {
        panic!(
            "socket {} for daemon pid {pid} should be observable: {error}",
            socket.display()
        )
    });
    assert!(
        socket_metadata.file_type().is_socket(),
        "socket {} for daemon pid {pid} should be a Unix socket",
        socket.display()
    );
    assert_eq!(
        socket_metadata.permissions().mode() & 0o777,
        0o600,
        "socket {} for daemon pid {pid} has mode {:o}, expected 600",
        socket.display(),
        socket_metadata.permissions().mode() & 0o777
    );

    let client = daemon
        .connect()
        .await
        .expect("typed client should connect to the detached daemon");
    assert_eq!(
        client.version().semver,
        "0.1.0",
        "daemon pid {pid} negotiated an unexpected contract semver"
    );
    client
        .close()
        .await
        .expect("client should close cleanly against the detached daemon");

    let stderr = daemon.stderr().await;
    let status = daemon
        .stop()
        .await
        .expect("detached daemon should stop cleanly");
    assert!(
        status.success(),
        "daemon pid {pid} exited with {status}; stderr:\n{stderr}"
    );

    let (probe, probe_error) = probe_pid(pid);
    assert_eq!(
        probe, -1,
        "daemon pid {pid} survived stop; no process should remain; stderr:\n{stderr}"
    );
    assert_eq!(
        probe_error.raw_os_error(),
        Some(libc::ESRCH),
        "expected ESRCH for stopped daemon pid {pid}, got {probe_error}; stderr:\n{stderr}"
    );
    assert!(
        !socket.exists(),
        "socket {} survived stop of daemon pid {pid}; stderr:\n{stderr}",
        socket.display()
    );
    assert!(
        !runtime_dir.exists(),
        "runtime dir {} survived stop of daemon pid {pid}; stderr:\n{stderr}",
        runtime_dir.display()
    );
    assert!(
        !data_dir.exists(),
        "data dir {} survived stop of daemon pid {pid}; stderr:\n{stderr}",
        data_dir.display()
    );
}

#[tokio::test]
async fn auto_spawn_uses_fresh_paths_per_instance() {
    let (first, second) = tokio::join!(AutoDaemon::spawn(), AutoDaemon::spawn());
    let first = first.expect("first detached daemon should become ready");
    let second = second.expect("second detached daemon should become ready");
    let first_pid = first.pid();
    let second_pid = second.pid();

    assert_ne!(
        first.socket_path(),
        second.socket_path(),
        "daemons pid {first_pid} and pid {second_pid} share a socket path"
    );
    assert_ne!(
        first.runtime_dir(),
        second.runtime_dir(),
        "daemons pid {first_pid} and pid {second_pid} share a runtime dir"
    );
    assert_ne!(
        first.data_dir(),
        second.data_dir(),
        "daemons pid {first_pid} and pid {second_pid} share a data dir"
    );

    let first_client = first
        .connect()
        .await
        .expect("first detached daemon should accept a client");
    let second_client = second
        .connect()
        .await
        .expect("second detached daemon should accept a client");
    assert_eq!(
        first_client.version().semver,
        "0.1.0",
        "first daemon pid {first_pid} negotiated an unexpected contract semver"
    );
    assert_eq!(
        second_client.version().semver,
        "0.1.0",
        "second daemon pid {second_pid} negotiated an unexpected contract semver"
    );
    first_client
        .close()
        .await
        .expect("first client should close cleanly");
    second_client
        .close()
        .await
        .expect("second client should close cleanly");

    let first_stderr = first.stderr().await;
    let second_stderr = second.stderr().await;
    let first_status = first
        .stop()
        .await
        .expect("first detached daemon should stop cleanly");
    let second_status = second
        .stop()
        .await
        .expect("second detached daemon should stop cleanly");
    assert!(
        first_status.success(),
        "first daemon pid {first_pid} exited with {first_status}; stderr:\n{first_stderr}"
    );
    assert!(
        second_status.success(),
        "second daemon pid {second_pid} exited with {second_status}; stderr:\n{second_stderr}"
    );
}

#[tokio::test]
async fn auto_spawn_can_stop_a_daemon_by_socket_alone() {
    let daemon = AutoDaemon::spawn()
        .await
        .expect("detached daemon should become ready");
    let pid = daemon.pid();
    let socket = daemon.socket_path().to_path_buf();

    // Only the socket path crosses the boundary: no struct, no pid, no child.
    AutoDaemon::stop_at_socket(&socket)
        .await
        .expect("socket-only stop should stop the detached daemon");

    let (probe, probe_error) = probe_pid(pid);
    assert_eq!(
        probe, -1,
        "daemon pid {pid} survived a socket-only stop; no process should remain"
    );
    assert_eq!(
        probe_error.raw_os_error(),
        Some(libc::ESRCH),
        "expected ESRCH for socket-stopped daemon pid {pid}, got {probe_error}"
    );
    assert!(
        !socket.exists(),
        "socket {} survived a socket-only stop of daemon pid {pid}",
        socket.display()
    );

    // The daemon was already stopped and reaped, so dropping the guard must
    // not signal the pid again; it only removes its own temporary root.
    drop(daemon);
}

/// What the panicking thread reports about the daemon it started.
struct StartedDaemon {
    pid: u32,
    socket: PathBuf,
    runtime_dir: PathBuf,
    data_dir: PathBuf,
}

#[test]
fn panic_with_auto_daemon_reaps_process_and_removes_directories() {
    let (started_tx, started_rx) = mpsc::channel();

    let thread = thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime should build");
        runtime.block_on(async move {
            let daemon = AutoDaemon::spawn()
                .await
                .expect("detached daemon should become ready");
            started_tx
                .send(StartedDaemon {
                    pid: daemon.pid(),
                    socket: daemon.socket_path().to_path_buf(),
                    runtime_dir: daemon.runtime_dir().to_path_buf(),
                    data_dir: daemon.data_dir().to_path_buf(),
                })
                .expect("test thread should still be listening");
            panic!("intentional panic while the detached daemon guard is live");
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

    // The guard must have SIGKILLed the session-leader daemon and removed the
    // temporary root, so the pid is free and every path is gone.
    let (probe, probe_error) = probe_pid(started.pid);
    assert_eq!(
        probe, -1,
        "daemon pid {} survived the panic; no detached process should be left behind",
        started.pid
    );
    assert_eq!(
        probe_error.raw_os_error(),
        Some(libc::ESRCH),
        "expected ESRCH for reaped daemon pid {}, got {probe_error}",
        started.pid
    );
    assert!(
        !started.socket.exists(),
        "socket {} survived the panic of daemon pid {}; the guard should remove the temporary root",
        started.socket.display(),
        started.pid
    );
    assert!(
        !started.runtime_dir.exists(),
        "runtime dir {} survived the panic of daemon pid {}; the guard should remove the temporary root",
        started.runtime_dir.display(),
        started.pid
    );
    assert!(
        !started.data_dir.exists(),
        "data dir {} survived the panic of daemon pid {}; the guard should remove the temporary root",
        started.data_dir.display(),
        started.pid
    );
}
