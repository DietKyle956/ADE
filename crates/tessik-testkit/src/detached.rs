//! A fully detached `tessikd` for tests that must not hold a `Child` handle.
//!
//! [`AutoDaemon`] owns a fresh temporary root, creates owner-only runtime and
//! data directories, starts `tessikd` in its own session, and waits for the
//! contract handshake before reporting success. It never keeps a
//! [`std::process::Child`]: a named reaper thread owns the child and reports
//! its exit status over a channel, so [`AutoDaemon::stop`] signals the recorded
//! pid and confirms the process exited and removed its socket.
//! [`AutoDaemon::stop_at_socket`] covers a daemon addressed only by its socket,
//! recovering the pid from `SO_PEERCRED` without any stored handle. Dropping an
//! unstopped daemon sends `SIGKILL` and removes the temporary root so a
//! panicking test still leaves no process or files behind.

use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tessik_protocol::Client;
use tessik_protocol::paths::DAEMON_LOG_FILE;
use tokio::time::sleep;

use crate::TestkitError;
use crate::layout::DaemonLayout;

/// A detached `tessikd` with its own temporary root, socket, and data dir.
///
/// The process is never represented by a [`std::process::Child`]: a reaper
/// thread owns the child and forwards its exit status over a channel, so the
/// daemon can be signalled by pid and can outlive the scope that spawned it
/// without leaking a handle.
#[derive(Debug)]
pub struct AutoDaemon {
    /// Where the socket, runtime dir, and data dir live beneath the temp root.
    layout: DaemonLayout,
    /// Owns the temporary root; removing it removes every daemon path.
    _tempdir: TempDir,
    /// Process id recorded at spawn, used for signalling.
    pid: u32,
    /// Combined stdout and stderr log the daemon appends to.
    log_path: PathBuf,
    /// Exit status the reaper thread reports once the daemon is gone.
    exits: Receiver<io::Result<ExitStatus>>,
    /// Set once the daemon is known to have been reaped, so `Drop` is inert.
    stopped: bool,
}

impl AutoDaemon {
    /// Owns a fresh temp root; creates owner-only runtime and data dirs; spawns
    /// a detached `tessikd` in its own session; waits for the Contract handshake.
    ///
    /// Readiness is [`Client::connect`] succeeding, exactly as for
    /// [`crate::TestDaemon`]: the typed client negotiates `contract.version`
    /// before it hands back a connection. The child gets a cleared environment
    /// and explicit `--socket`/`--data-dir` flags, its stdin is null, and its
    /// stdout and stderr append to the owner-only daemon log.
    pub async fn spawn() -> Result<AutoDaemon, crate::TestkitError> {
        let binary = crate::binary(crate::DAEMON_BINARY)?;

        let tempdir = TempDir::new()?;
        let layout = DaemonLayout::from_root(tempdir.path());
        layout.create_owned_dirs()?;

        let log_path = layout.daemon_log_path();
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&log_path)?;
        let stderr_log = log.try_clone()?;

        let mut command = std::process::Command::new(&binary);
        command
            .arg("--socket")
            .arg(layout.socket_path())
            .arg("--data-dir")
            .arg(layout.data_dir())
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(stderr_log));

        // SAFETY: `pre_exec` runs in the child between `fork` and `exec`, where
        // only async-signal-safe work is allowed. `setsid` is async-signal-safe,
        // touches no allocator, lock, or Rust runtime state, and cannot unwind,
        // so it is safe there. It puts the daemon in a new session with no
        // controlling terminal, detaching it from the test's process group.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let mut child = command.spawn().map_err(|source| TestkitError::Spawn {
            name: crate::DAEMON_BINARY.to_owned(),
            source,
        })?;
        let pid = child.id();

        // The reaper owns the only `Child` handle. `AutoDaemon` keeps just the
        // pid and the channel, so no process handle is ever stored on it.
        let (exits_tx, exits) = mpsc::channel();
        std::thread::Builder::new()
            .name(format!("tessikd-{pid}-reaper"))
            .spawn(move || {
                let _ = exits_tx.send(child.wait());
            })
            .map_err(|source| {
                // The failed thread dropped the `Child` without waiting, so
                // signal the daemon by pid instead of leaking a running process.
                let _ = signal(pid, libc::SIGKILL);
                TestkitError::Spawn {
                    name: crate::DAEMON_BINARY.to_owned(),
                    source,
                }
            })?;

        let started = Instant::now();
        let mut last_error = String::from("daemon has not answered contract.version yet");

        loop {
            match exits.try_recv() {
                Ok(Ok(status)) => {
                    let stderr = crate::read_log(&log_path).await;
                    return Err(TestkitError::ExitedEarly {
                        status: status.to_string(),
                        stderr,
                    });
                }
                Ok(Err(source)) => {
                    kill_and_reap(pid, &exits);
                    return Err(TestkitError::Spawn {
                        name: crate::DAEMON_BINARY.to_owned(),
                        source,
                    });
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    kill_and_reap(pid, &exits);
                    return Err(TestkitError::Spawn {
                        name: crate::DAEMON_BINARY.to_owned(),
                        source: io::Error::other(
                            "daemon reaper thread ended without reporting the child's exit",
                        ),
                    });
                }
            }

            let remaining = crate::READY_TIMEOUT.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                kill_and_reap(pid, &exits);
                let stderr = crate::read_log(&log_path).await;
                return Err(TestkitError::ReadyTimeout {
                    timeout: crate::READY_TIMEOUT,
                    last_error,
                    stderr,
                });
            }

            let probe = tokio::time::timeout(remaining, async {
                // `connect` completes the contract handshake, so a returned
                // client has already been accepted by the daemon.
                let client = Client::connect(layout.socket_path()).await?;
                let version = client.version().clone();
                let _ = client.close().await;
                Ok::<_, tessik_protocol::ProtocolError>(version)
            })
            .await;

            match probe {
                Ok(Ok(_)) => {
                    return Ok(AutoDaemon {
                        layout,
                        _tempdir: tempdir,
                        pid,
                        log_path,
                        exits,
                        stopped: false,
                    });
                }
                Ok(Err(error)) => last_error = error.to_string(),
                Err(_) => {
                    kill_and_reap(pid, &exits);
                    let stderr = crate::read_log(&log_path).await;
                    let last_error = format!("readiness probe timed out after {remaining:?}");
                    return Err(TestkitError::ReadyTimeout {
                        timeout: crate::READY_TIMEOUT,
                        last_error,
                        stderr,
                    });
                }
            }

            sleep(crate::READY_POLL_INTERVAL).await;
        }
    }

    /// Process id of the detached daemon.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Path of the daemon's Unix socket inside the temporary root.
    pub fn socket_path(&self) -> &std::path::Path {
        self.layout.socket_path()
    }

    /// Owner-only runtime directory holding the socket and lock files.
    pub fn runtime_dir(&self) -> &std::path::Path {
        self.layout.runtime_dir()
    }

    /// Owner-only data directory holding the daemon's persistent files.
    pub fn data_dir(&self) -> &std::path::Path {
        self.layout.data_dir()
    }

    /// Path of the instance lock file inside the runtime directory.
    pub fn instance_lock_path(&self) -> std::path::PathBuf {
        self.layout.instance_lock_path()
    }

    /// Path of the pid file inside the runtime directory.
    pub fn pid_file_path(&self) -> std::path::PathBuf {
        self.layout.pid_file_path()
    }

    /// Path of the spawn lock file inside the runtime directory.
    pub fn spawn_lock_path(&self) -> std::path::PathBuf {
        self.layout.spawn_lock_path()
    }

    /// Connects a typed client to the detached daemon, completing the handshake.
    pub async fn connect(&self) -> Result<tessik_protocol::Client, crate::TestkitError> {
        Ok(Client::connect(self.layout.socket_path()).await?)
    }

    /// Captured stderr of the detached daemon, used in failure messages.
    pub async fn stderr(&self) -> String {
        crate::read_log(&self.log_path).await
    }

    /// Sends `SIGTERM` by pid, confirms exit and socket removal, and never
    /// uses a `Child` handle.
    ///
    /// A daemon that ignores `SIGTERM` for the shutdown timeout is `SIGKILL`ed
    /// and waited for once more; a non-successful exit status is a
    /// [`TestkitError::Shutdown`]. Because `self` is consumed, the owned
    /// temporary root is removed when this method returns either way.
    pub async fn stop(mut self) -> Result<std::process::ExitStatus, crate::TestkitError> {
        let pid = self.pid;

        // A status the reaper already reported means the child was reaped and
        // the pid may have been recycled, so `stop` must not signal it. A
        // reported wait failure is surfaced as-is.
        let status = match self.poll_exit() {
            Some(Ok(status)) => {
                self.stopped = true;
                status
            }
            Some(Err(error)) => {
                let stderr = self.stderr().await;
                return Err(TestkitError::Shutdown {
                    message: format!("failed to wait for daemon pid {pid} exit: {error}"),
                    stderr,
                });
            }
            None => {
                let status = self.terminate(pid).await?;
                self.stopped = true;
                status
            }
        };

        if !status.success() {
            let stderr = self.stderr().await;
            return Err(TestkitError::Shutdown {
                message: format!("daemon pid {pid} exited with {status}"),
                stderr,
            });
        }

        let started = Instant::now();
        while self.layout.socket_path().exists() {
            if started.elapsed() >= crate::SHUTDOWN_TIMEOUT {
                let socket = self.layout.socket_path().display().to_string();
                let stderr = self.stderr().await;
                return Err(TestkitError::Shutdown {
                    message: format!("daemon pid {pid} left its socket at {socket}"),
                    stderr,
                });
            }
            sleep(crate::SHUTDOWN_POLL_INTERVAL).await;
        }

        Ok(status)
    }

    /// Stops a daemon addressed only by its socket, without any `Child` handle.
    ///
    /// Connects to the socket, reads the peer pid from `SO_PEERCRED`, sends
    /// `SIGTERM`, then polls until both the socket file and the process
    /// disappear. The budget is up to two `SHUTDOWN_TIMEOUT` windows: one after
    /// `SIGTERM`, and one after an escalating `SIGKILL`. A process that
    /// outlives both is reported as a `TestkitError::Shutdown`. `Ok(())` is
    /// returned only when the socket file is gone and `kill(pid, 0)` reports
    /// `ESRCH`, so this can stop a daemon whose spawning scope has already
    /// ended. The pid check assumes the daemon's OS parent reaps it after exit;
    /// an unreaped zombie is reported as a timeout even though it has stopped.
    pub async fn stop_at_socket(socket: impl AsRef<Path>) -> Result<(), crate::TestkitError> {
        let socket = socket.as_ref();

        let stream = match tokio::net::UnixStream::connect(socket).await {
            Ok(stream) => stream,
            Err(error) => {
                let message = format!("failed to connect to socket {}: {error}", socket.display());
                return Err(shutdown_error(message, socket).await);
            }
        };
        let pid = match stream.peer_cred().and_then(|cred| {
            cred.pid()
                .map(|pid| Ok(pid as u32))
                .unwrap_or_else(|| Err(io::Error::other("peer credentials report no pid")))
        }) {
            Ok(pid) => pid,
            Err(error) => {
                let message = format!(
                    "failed to read peer credentials from socket {}: {error}",
                    socket.display()
                );
                return Err(shutdown_error(message, socket).await);
            }
        };
        drop(stream);

        if let Err(error) = signal(pid, libc::SIGTERM) {
            let message = format!(
                "failed to send SIGTERM to daemon pid {pid} at {}: {error}",
                socket.display()
            );
            return Err(shutdown_error(message, socket).await);
        }

        if wait_gone(socket, pid, crate::SHUTDOWN_TIMEOUT).await {
            return Ok(());
        }

        let _ = signal(pid, libc::SIGKILL);
        if wait_gone(socket, pid, crate::SHUTDOWN_TIMEOUT).await {
            let message = format!(
                "daemon pid {pid} ignored SIGTERM for {:?} and was killed",
                crate::SHUTDOWN_TIMEOUT
            );
            return Err(shutdown_error(message, socket).await);
        }

        let message = format!(
            "daemon pid {pid} did not exit within {:?} of SIGTERM or SIGKILL",
            crate::SHUTDOWN_TIMEOUT
        );
        Err(shutdown_error(message, socket).await)
    }

    /// `SIGTERM`s the daemon and escalates to `SIGKILL` if it does not exit.
    ///
    /// Returns the reaped exit status, or a shutdown failure when the signal
    /// cannot be delivered or the process outlives both timeouts. The caller
    /// marks the daemon stopped only after a status was received, so `Drop`
    /// remains the last-resort reaper for the error paths.
    async fn terminate(&self, pid: u32) -> Result<std::process::ExitStatus, crate::TestkitError> {
        if let Err(error) = signal(pid, libc::SIGTERM) {
            let stderr = self.stderr().await;
            return Err(TestkitError::Shutdown {
                message: format!("failed to send SIGTERM to pid {pid}: {error}"),
                stderr,
            });
        }

        match self.wait_exit(crate::SHUTDOWN_TIMEOUT) {
            Ok(Some(status)) => Ok(status),
            Ok(None) => {
                let _ = signal(pid, libc::SIGKILL);
                match self.wait_exit(crate::SHUTDOWN_TIMEOUT) {
                    Ok(Some(status)) => Ok(status),
                    Ok(None) => {
                        let stderr = self.stderr().await;
                        Err(TestkitError::Shutdown {
                            message: format!(
                                "daemon pid {pid} did not exit within {:?} of SIGTERM or SIGKILL",
                                crate::SHUTDOWN_TIMEOUT
                            ),
                            stderr,
                        })
                    }
                    Err(error) => {
                        let stderr = self.stderr().await;
                        Err(TestkitError::Shutdown {
                            message: format!("failed to wait for daemon pid {pid} exit: {error}"),
                            stderr,
                        })
                    }
                }
            }
            Err(error) => {
                let stderr = self.stderr().await;
                Err(TestkitError::Shutdown {
                    message: format!("failed to wait for daemon pid {pid} exit: {error}"),
                    stderr,
                })
            }
        }
    }

    /// Waits up to `timeout` for the reaper to report the daemon's exit.
    ///
    /// `Ok(None)` means nothing was reported in time. A disconnected channel
    /// means the reaper never forwarded a status, which also leaves the child
    /// unreaped, so the pid remains safe to signal.
    fn wait_exit(&self, timeout: Duration) -> Result<Option<ExitStatus>, io::Error> {
        match self.exits.recv_timeout(timeout) {
            Ok(result) => result.map(Some),
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => Ok(None),
        }
    }

    /// Returns the exit status the reaper already reported, without blocking.
    ///
    /// `Some` means the daemon was reaped and its pid may already belong to
    /// another process. `None` means no status is available yet and the child
    /// is still unreaped, so the pid remains safe to signal.
    fn poll_exit(&self) -> Option<io::Result<ExitStatus>> {
        self.exits.try_recv().ok()
    }
}

impl Drop for AutoDaemon {
    fn drop(&mut self) {
        if self.stopped {
            return;
        }
        if already_reaped(&self.exits) {
            return;
        }

        let pid = self.pid;
        // Reap synchronously so a panicking test leaves no detached daemon
        // behind. `Drop` cannot await, so the reaper channel is drained with a
        // blocking receive and the log is read with sync I/O on the failure
        // path only. Never panic here.
        //
        // SAFETY: the reaper has not reported an exit, so the child is still
        // unreaped and the recorded pid names it rather than a reused pid
        // (apart from the instant between the reaper's `wait` and its send).
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
        self.stopped = true;
        if self.exits.recv_timeout(crate::SHUTDOWN_TIMEOUT).is_err() {
            let log = std::fs::read_to_string(&self.log_path).unwrap_or_else(|error| {
                format!("<failed to read log {}: {error}>", self.log_path.display())
            });
            eprintln!(
                "tessikd pid {pid} did not exit within {:?} of SIGKILL; daemon log:\n{log}",
                crate::SHUTDOWN_TIMEOUT
            );
        }
    }
}

/// Builds a shutdown failure carrying the daemon log nearest `socket`.
async fn shutdown_error(message: String, socket: &Path) -> TestkitError {
    TestkitError::Shutdown {
        message,
        stderr: sibling_log(socket).await,
    }
}

/// Reads the daemon log beside `socket`, or an empty string when none exists.
///
/// Only the socket path is available, so the log location is a best-effort
/// guess over the layouts the testkit supports, tried in order:
/// `runtime_dir/daemon.log` (log in the runtime dir), `runtime_dir/../data/`
/// (the conventional `root/runtime` + `root/data` split), and
/// `runtime_dir/data/` (data directory nested under the runtime one). A socket
/// with no parent has no discoverable log.
async fn sibling_log(socket: &Path) -> String {
    let Some(runtime_dir) = socket.parent() else {
        return String::new();
    };
    let mut candidates = vec![runtime_dir.join(DAEMON_LOG_FILE)];
    if let Some(root) = runtime_dir.parent() {
        candidates.push(root.join("data").join(DAEMON_LOG_FILE));
    }
    candidates.push(runtime_dir.join("data").join(DAEMON_LOG_FILE));
    for path in candidates {
        if path.is_file() {
            return crate::read_log(&path).await;
        }
    }
    String::new()
}

/// Polls until `socket` is gone and `pid` reports `ESRCH`, or `timeout` elapses.
async fn wait_gone(socket: &Path, pid: u32, timeout: Duration) -> bool {
    let started = Instant::now();
    loop {
        if !socket.exists() && pid_is_gone(pid) {
            return true;
        }
        if started.elapsed() >= timeout {
            return false;
        }
        sleep(crate::SHUTDOWN_POLL_INTERVAL).await;
    }
}

/// Returns whether signal 0 reports `ESRCH`, meaning `pid` names no process.
fn pid_is_gone(pid: u32) -> bool {
    // SAFETY: signal 0 performs no permission or delivery check beyond pid
    // validity; it delivers nothing and touches no memory.
    (unsafe { libc::kill(pid as libc::pid_t, 0) }) == -1
        && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// Sends `signal` to `pid`, treating an already-gone process as success.
fn signal(pid: u32, signal: libc::c_int) -> io::Result<()> {
    // SAFETY: `pid` names either a child this value spawned and has not reaped
    // or the daemon read from the socket's peer credentials; in both cases
    // signal 0 and SIGKILL/SIGTERM perform no memory-unsafe work.
    if (unsafe { libc::kill(pid as libc::pid_t, signal) }) == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(error)
    }
}

/// `SIGKILL`s the daemon and drains the reaper so no process is left behind.
///
/// A reaped daemon is skipped: its pid may already belong to another process.
fn kill_and_reap(pid: u32, exits: &Receiver<io::Result<ExitStatus>>) {
    if already_reaped(exits) {
        return;
    }
    let _ = signal(pid, libc::SIGKILL);
    let _ = exits.recv_timeout(crate::SHUTDOWN_TIMEOUT);
}

/// Returns whether the reaper already reported the daemon's exit.
///
/// `true` means the child was reaped, so the recorded pid may already belong to
/// another process and must not be signalled. `false` means no status is
/// available yet: the child is normally still unreaped (a reported wait
/// failure also leaves it unreaped), so callers may signal the pid, accepting
/// the tiny race between the reaper's `wait` returning and its send.
fn already_reaped(exits: &Receiver<io::Result<ExitStatus>>) -> bool {
    matches!(exits.try_recv(), Ok(Ok(_)))
}
