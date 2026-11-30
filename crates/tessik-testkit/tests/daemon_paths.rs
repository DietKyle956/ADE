//! Black-box process tests for daemon path resolution and ownership.
//!
//! Each test spawns the real `tessikd` binary and observes only what an
//! operator can see: the filesystem modes of the socket and directories it
//! created, its exit status, and its stderr diagnostics. Nothing here reaches
//! into daemon internals or reads the test process environment; every path and
//! variable reaches the child through the testkit.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use tempfile::tempdir;
use tessik_testkit::{DaemonPaths, TestCommand, TestDaemon, TestDaemonConfig};

/// Returns the permission bits of `path`, refusing to follow a symlink.
fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path)
        .unwrap_or_else(|error| panic!("failed to stat {}: {error}", path.display()))
        .permissions()
        .mode()
        & 0o777
}

/// Spawns a daemon with the default `Flags` paths plus `env`.
async fn spawn_with_env(env: Vec<(std::ffi::OsString, std::ffi::OsString)>) -> TestDaemon {
    TestDaemon::spawn_with(TestDaemonConfig {
        env,
        ..Default::default()
    })
    .await
    .expect("daemon should become ready")
}

#[tokio::test]
async fn xdg_runtime_and_data_directories_and_socket_are_user_only() {
    let daemon = TestDaemon::spawn_with(TestDaemonConfig {
        paths: DaemonPaths::Xdg,
        ..Default::default()
    })
    .await
    .expect("daemon should become ready in Xdg mode");

    assert_eq!(
        mode(daemon.runtime_dir()),
        0o700,
        "runtime directory {} should be user-only, stderr: {}",
        daemon.runtime_dir().display(),
        daemon.stderr().await
    );
    assert_eq!(
        mode(daemon.data_dir()),
        0o700,
        "data directory {} should be user-only, stderr: {}",
        daemon.data_dir().display(),
        daemon.stderr().await
    );
    assert_eq!(
        mode(daemon.socket_path()),
        0o600,
        "socket {} should be user-only, stderr: {}",
        daemon.socket_path().display(),
        daemon.stderr().await
    );

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn env_overrides_take_precedence_over_xdg_defaults() {
    let daemon = TestDaemon::spawn_with(TestDaemonConfig {
        paths: DaemonPaths::EnvOverrides,
        ..Default::default()
    })
    .await
    .expect("daemon should become ready with environment overrides");

    assert!(
        daemon.data_dir().is_dir(),
        "data directory {} should exist, stderr: {}",
        daemon.data_dir().display(),
        daemon.stderr().await
    );
    assert_eq!(
        mode(daemon.data_dir()),
        0o700,
        "data directory {} should be user-only",
        daemon.data_dir().display()
    );

    if let Some(path) = daemon.xdg_runtime_dir() {
        assert!(
            !path.exists(),
            "decoy XDG runtime directory {} should not be created",
            path.display()
        );
    }
    if let Some(path) = daemon.xdg_data_home() {
        assert!(
            !path.exists(),
            "decoy XDG data home {} should not be created",
            path.display()
        );
    }

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn explicit_flags_take_precedence_over_environment() {
    let tmp = tempdir().expect("temp dir should be created");
    let flag_socket = tmp.path().join("flag.sock");
    let flag_data = tmp.path().join("flag-data");
    let env_socket = tmp.path().join("env.sock");
    let env_data = tmp.path().join("env-data");

    let daemon = TestDaemon::spawn_with(TestDaemonConfig {
        env: vec![
            ("TESSIK_SOCKET".into(), env_socket.clone().into_os_string()),
            ("TESSIK_DATA_DIR".into(), env_data.clone().into_os_string()),
        ],
        paths: DaemonPaths::Explicit {
            socket: flag_socket.clone(),
            data_dir: flag_data.clone(),
        },
        ..Default::default()
    })
    .await
    .expect("daemon should become ready with explicit flags");

    assert_eq!(
        daemon.socket_path(),
        flag_socket,
        "daemon should listen on the flag socket"
    );
    assert!(
        flag_data.is_dir(),
        "flag data directory {} should exist",
        flag_data.display()
    );
    assert_eq!(
        mode(&flag_data),
        0o700,
        "flag data directory {} should be user-only",
        flag_data.display()
    );
    assert!(
        !env_socket.exists(),
        "environment socket {} should be ignored",
        env_socket.display()
    );
    assert!(
        !env_data.exists(),
        "environment data directory {} should be ignored",
        env_data.display()
    );

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn daemon_logs_request_id_and_method_fields() {
    let daemon = spawn_with_env(Vec::new()).await;

    let mut client = daemon.connect().await.expect("client should connect");
    client
        .contract_version()
        .await
        .expect("contract.version should succeed");
    client.close().await.expect("client should close cleanly");

    let deadline = Instant::now() + Duration::from_secs(2);
    let stderr = loop {
        let stderr = daemon.stderr().await;
        if stderr.contains("request_id=") && stderr.contains("method=contract.version") {
            break stderr;
        }
        if Instant::now() >= deadline {
            panic!("daemon stderr never logged the request fields: {stderr:?}");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };

    assert!(
        stderr.contains("request_id="),
        "stderr should carry the request id field: {stderr:?}"
    );
    assert!(
        stderr.contains("method=contract.version"),
        "stderr should carry the method field: {stderr:?}"
    );

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn log_filter_suppresses_request_fields() {
    let daemon = spawn_with_env(vec![("TESSIK_LOG".into(), "error".into())]).await;

    let mut client = daemon.connect().await.expect("client should connect");
    client
        .contract_version()
        .await
        .expect("contract.version should succeed");
    client.close().await.expect("client should close cleanly");

    // Give the daemon time to flush any log it would have emitted.
    tokio::time::sleep(Duration::from_millis(300)).await;

    let stderr = daemon.stderr().await;
    assert!(
        !stderr.contains("request_id="),
        "an error filter should suppress request id logs: {stderr:?}"
    );
    assert!(
        !stderr.contains("method=contract.version"),
        "an error filter should suppress request method logs: {stderr:?}"
    );

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn invalid_log_filter_falls_back_to_info() {
    // An unparseable filter must not keep the daemon from starting; it warns
    // and falls back to `info`, which is verbose enough to log requests.
    // `tessik=nonsense` names a real target with an unknown level, which
    // `EnvFilter` rejects; a bare multi-word value would parse as several
    // valid target directives and silently suppress the request logs.
    let daemon = spawn_with_env(vec![("TESSIK_LOG".into(), "tessik=nonsense".into())]).await;

    let mut client = daemon.connect().await.expect("client should connect");
    client
        .contract_version()
        .await
        .expect("contract.version should succeed");
    client.close().await.expect("client should close cleanly");

    let deadline = Instant::now() + Duration::from_secs(2);
    let stderr = loop {
        let stderr = daemon.stderr().await;
        if stderr.contains("method=contract.version") {
            break stderr;
        }
        if Instant::now() >= deadline {
            panic!("daemon stderr never logged the request with the info fallback: {stderr:?}");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };

    assert!(
        stderr.contains("invalid TESSIK_LOG filter"),
        "stderr should warn about the invalid filter: {stderr:?}"
    );
    assert!(
        stderr.contains("request_id="),
        "the info fallback should log request ids: {stderr:?}"
    );

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn unusable_socket_paths_exit_non_zero_without_hanging() {
    let tmp = tempdir().expect("temp dir should be created");

    // A relative socket path cannot be resolved.
    let output = TestCommand::binary("tessikd")
        .expect("tessikd binary should exist")
        .arg("--socket")
        .arg("relative.sock")
        .arg("--data-dir")
        .arg(tmp.path().join("data-relative"))
        .output_within(Duration::from_secs(5))
        .expect("a relative socket path must not hang the daemon");
    assert!(
        !output.status.success(),
        "relative socket path should exit non-zero, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("must be absolute"),
        "stderr should explain the relative path: {stderr}"
    );

    // A socket underneath a regular file cannot have its runtime directory made.
    let blocker = tmp.path().join("blocker");
    std::fs::write(&blocker, b"not a directory").expect("blocker file should be written");
    let output = TestCommand::binary("tessikd")
        .expect("tessikd binary should exist")
        .arg("--socket")
        .arg(blocker.join("tessikd.sock"))
        .arg("--data-dir")
        .arg(tmp.path().join("data-blocker"))
        .output_within(Duration::from_secs(5))
        .expect("an unmakeable runtime directory must not hang the daemon");
    assert!(
        !output.status.success(),
        "unmakeable runtime directory should exit non-zero, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("failed to create runtime directory"),
        "stderr should name the runtime directory failure: {stderr}"
    );

    // A socket path that is itself a directory cannot be bound.
    let occupied_socket = tmp.path().join("occupied.sock");
    std::fs::create_dir(&occupied_socket).expect("occupied socket directory should be created");
    let output = TestCommand::binary("tessikd")
        .expect("tessikd binary should exist")
        .arg("--socket")
        .arg(&occupied_socket)
        .arg("--data-dir")
        .arg(tmp.path().join("data-occupied"))
        .output_within(Duration::from_secs(5))
        .expect("a directory at the socket path must not hang the daemon");
    assert!(
        !output.status.success(),
        "a directory at the socket path should exit non-zero, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("failed to bind Unix socket"),
        "stderr should name the bind failure: {stderr}"
    );
}
