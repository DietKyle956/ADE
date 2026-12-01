//! Black-box test for a version mismatch observed while polling a spawned
//! daemon.
//!
//! The client starts a fake daemon that never listens itself; a server task in
//! the test binds the socket and answers the readiness probe's
//! `contract.version` request with a version-mismatch error. The client must
//! return that error immediately instead of retrying until its deadline, and
//! it must never start a second daemon. Everything is observed through the
//! public protocol seam: the socket, the requests on it, and the files the
//! spawner did or did not create.

use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use tessik_protocol::{
    ErrorCode, Request, ResolvedPaths, Response, SpawnOptions, connect_or_spawn, read_frame,
    write_frame,
};
use tessik_testkit::DaemonLayout;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

/// How often the test re-checks a file or a process.
const POLL_INTERVAL: Duration = Duration::from_millis(25);
/// How long the test waits for the client to spawn the fake daemon.
const SPAWN_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the test waits for a SIGKILLed fake daemon to be reaped.
const KILL_TIMEOUT: Duration = Duration::from_secs(5);

/// Writes an executable shell script at `path`.
fn write_executable(path: &Path, body: &str) {
    if let Err(error) = std::fs::write(path, body) {
        panic!("failed to write {}: {error}", path.display());
    }
    if let Err(error) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)) {
        panic!("failed to chmod {}: {error}", path.display());
    }
}

/// Reports whether `pid` names a process, counting an unreaped zombie.
fn process_exists(pid: u32) -> bool {
    let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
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

/// Kills the fake daemon this test started, even on an assertion failure.
struct FakeDaemon {
    /// The pid of the fake daemon process.
    pid: u32,
    /// Whether [`FakeDaemon::kill`] already signalled and reaped the process.
    killed: bool,
}

impl FakeDaemon {
    /// Finds the process whose command line keeps `script`, panicking if absent.
    fn find(script: &Path) -> Self {
        match find_fake_pid(script) {
            Some(pid) => Self { pid, killed: false },
            None => panic!("no process keeps {} in its command line", script.display()),
        }
    }

    /// SIGKILLs the fake daemon and waits until it has been reaped.
    fn kill(&mut self) {
        if self.killed {
            return;
        }
        if process_exists(self.pid) {
            // SAFETY: the pid named a process in this test; a gone or reused
            // pid makes the signal fail harmlessly.
            let _ = unsafe { libc::kill(self.pid as libc::pid_t, libc::SIGKILL) };
        }
        let deadline = Instant::now() + KILL_TIMEOUT;
        while process_exists(self.pid) {
            assert!(
                Instant::now() < deadline,
                "fake daemon pid {} survived SIGKILL for {KILL_TIMEOUT:?}; it was not reaped",
                self.pid
            );
            std::thread::sleep(POLL_INTERVAL);
        }
        self.killed = true;
    }
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        if !self.killed && process_exists(self.pid) {
            // SAFETY: same pid the guard found in /proc; a gone pid is harmless.
            let _ = unsafe { libc::kill(self.pid as libc::pid_t, libc::SIGKILL) };
        }
    }
}

/// Serves the readiness probe with a version-mismatch response.
///
/// Waits until the client's spawner has created the daemon log, so the fake
/// daemon is already running, then binds the socket. The first connection's
/// `contract.version` request is answered with [`ErrorCode::VersionMismatch`],
/// and nothing else is ever served.
async fn serve_mismatch(layout: DaemonLayout) {
    let log_path = layout.daemon_log_path();
    let deadline = Instant::now() + SPAWN_TIMEOUT;
    while !log_path.exists() {
        assert!(
            Instant::now() < deadline,
            "the client never spawned the fake daemon; {} was not created",
            log_path.display()
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }

    let listener = UnixListener::bind(layout.socket_path()).unwrap_or_else(|error| {
        panic!(
            "failed to bind the fake daemon socket {}: {error}",
            layout.socket_path().display()
        )
    });
    let (stream, _) = listener
        .accept()
        .await
        .expect("the client readiness probe should connect");
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let frame = read_frame(&mut reader)
        .await
        .expect("the probe request frame should read")
        .expect("the probe should send a request frame");
    let request: Request =
        serde_json::from_slice(&frame).expect("the probe frame should decode as a request");
    assert_eq!(
        request.method, "contract.version",
        "the first request on a new connection should be the contract handshake"
    );

    let response = Response::error(
        Some(request.id),
        ErrorCode::VersionMismatch,
        "client protocol major 2 is outside 1..=1",
    );
    write_frame(&mut write_half, &response)
        .await
        .expect("the mismatch response should write");
    // The client may already have torn the connection down after reading the
    // response, so a failed shutdown is not a test failure.
    let _ = write_half.shutdown().await;
}

#[tokio::test]
async fn version_mismatch_during_spawn_polling_is_returned_without_a_second_daemon() {
    let root = tempfile::tempdir().expect("temporary root should be created");
    let layout = DaemonLayout::from_root(root.path());
    // The directories are created by the spawner, so their absence proves the
    // test never pre-created the layout.
    let paths = ResolvedPaths {
        socket: layout.socket_path().to_path_buf(),
        runtime_dir: layout.runtime_dir().to_path_buf(),
        data_dir: layout.data_dir().to_path_buf(),
        owns_runtime_dir: true,
        owns_data_dir: true,
    };
    assert!(
        !paths.runtime_dir.exists() && !paths.data_dir.exists(),
        "the test must not pre-create the directories the spawner owns"
    );

    let script = root.path().join("fake-tessikd.sh");
    // Keeping the script path in argv[0] lets the test find and kill the
    // process even though it re-executes `sleep`.
    write_executable(&script, "#!/bin/bash\nexec -a \"$0\" sleep 30\n");

    let server = tokio::spawn(serve_mismatch(layout.clone()));

    let started = Instant::now();
    let result = connect_or_spawn(
        &paths,
        &SpawnOptions {
            daemon_bin: Some(script.clone()),
            deadline: Duration::from_secs(5),
        },
    )
    .await;
    let elapsed = started.elapsed();
    // Find the fake daemon before asserting, so a failure cannot leak it.
    let mut fake = FakeDaemon::find(&script);

    let error = result.expect_err("a daemon rejecting the handshake must fail the spawn");
    assert_eq!(
        error.code,
        ErrorCode::VersionMismatch,
        "the probe should return the daemon's version mismatch: {error}"
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "the mismatch should be returned well before the 5s deadline, took {elapsed:?}"
    );
    assert!(
        error
            .message
            .contains("client protocol major 2 is outside 1..=1"),
        "the error should carry the daemon's message; got: {}",
        error.message
    );

    tokio::time::timeout(SPAWN_TIMEOUT, server)
        .await
        .expect("the fake server task should finish promptly")
        .expect("the fake server task should finish cleanly");

    assert!(
        !layout.pid_file_path().exists(),
        "the real daemon never started, so no pid should be published at {}",
        layout.pid_file_path().display()
    );

    fake.kill();
}
