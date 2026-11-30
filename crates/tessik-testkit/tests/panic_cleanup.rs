//! Proves the panic-safety contract of [`TestDaemon`].
//!
//! A test that panics after the daemon started must leave nothing behind: the
//! `Drop` guard has to reap the child process and remove the temporary
//! directory. The panic is raised on a dedicated thread so this test can join
//! it and observe the unwind, then inspect the process table and the
//! filesystem after the guard has run.

use std::io;
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;

use tessik_testkit::TestDaemon;

/// What the panicking thread reports about the daemon it started.
struct StartedDaemon {
    pid: u32,
    socket: PathBuf,
    data_dir: PathBuf,
}

#[test]
fn panic_after_spawn_leaves_no_daemon_process_or_workspace() {
    let (started_tx, started_rx) = mpsc::channel();

    let thread = thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime should build");
        runtime.block_on(async move {
            let daemon = TestDaemon::spawn()
                .await
                .expect("daemon should become ready");
            started_tx
                .send(StartedDaemon {
                    pid: daemon.pid(),
                    socket: daemon.socket_path().to_path_buf(),
                    data_dir: daemon.data_dir().to_path_buf(),
                })
                .expect("test thread should still be listening");
            panic!("intentional panic while the daemon guard is live");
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

    // The guard reaped the child synchronously, so the pid is free: probing it
    // with signal 0 must report ESRCH instead of success.
    // SAFETY: signal 0 performs no permission or delivery check beyond pid
    // validity; `started.pid` was a live child of this process.
    let probe = unsafe { libc::kill(started.pid as libc::pid_t, 0) };
    let probe_error = io::Error::last_os_error();
    assert_eq!(
        probe, -1,
        "daemon pid {} survived the panic; no child process should be left behind",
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
        "socket {} survived the panic; the guard should remove the temporary directory",
        started.socket.display()
    );
    assert!(
        !started.data_dir.exists(),
        "data dir {} survived the panic; the guard should remove the temporary directory",
        started.data_dir.display()
    );
}
