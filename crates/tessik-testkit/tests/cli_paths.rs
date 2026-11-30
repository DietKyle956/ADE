//! Black-box process tests for how the `tessik` CLI resolves paths.
//!
//! These tests spawn the real `tessik` binary next to the real `tessikd`
//! daemon and assert that the CLI and the daemon agree on where the socket and
//! data directory live. Each test relies only on the environment the testkit
//! gives its children; the test process environment is never read or mutated.

use std::path::Path;

use tessik_testkit::{DaemonPaths, TestCommand, TestDaemon, TestDaemonConfig};

/// Renders captured bytes for assertion messages.
fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Runs a command to completion, failing fast with captured output on error.
fn run(command: TestCommand) -> std::process::Output {
    command.output().expect("tessik CLI should run")
}

#[tokio::test]
async fn cli_agrees_with_daemon_on_xdg_paths() {
    let daemon = TestDaemon::spawn_with(TestDaemonConfig {
        paths: DaemonPaths::Xdg,
        ..TestDaemonConfig::default()
    })
    .await
    .expect("daemon should become ready");

    let output = run(daemon
        .cli_with_env()
        .expect("tessik CLI should be built")
        .arg("paths"));
    assert!(
        output.status.success(),
        "`tessik paths` failed with {}; stderr: {}",
        output.status,
        text(&output.stderr)
    );
    assert_eq!(
        text(&output.stdout),
        format!(
            "socket {}\ndata-dir {}\n",
            daemon.socket_path().display(),
            daemon.data_dir().display()
        )
    );

    let output = run(daemon
        .cli_with_env()
        .expect("tessik CLI should be built")
        .arg("version"));
    assert!(
        output.status.success(),
        "`tessik version` failed with {}; stderr: {}",
        output.status,
        text(&output.stderr)
    );
    assert_eq!(
        text(&output.stdout),
        "tessik 0.1.0\ncontract 0.1.0 (protocol 1, min client 1)\n"
    );

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn cli_uses_tessik_environment_overrides() {
    let daemon = TestDaemon::spawn_with(TestDaemonConfig {
        paths: DaemonPaths::EnvOverrides,
        ..TestDaemonConfig::default()
    })
    .await
    .expect("daemon should become ready");

    let output = run(daemon
        .cli_with_env()
        .expect("tessik CLI should be built")
        .arg("version"));
    assert!(
        output.status.success(),
        "`tessik version` failed with {}; stderr: {}",
        output.status,
        text(&output.stderr)
    );

    let output = run(daemon
        .cli_with_env()
        .expect("tessik CLI should be built")
        .arg("paths"));
    assert!(
        output.status.success(),
        "`tessik paths` failed with {}; stderr: {}",
        output.status,
        text(&output.stderr)
    );
    assert_eq!(
        text(&output.stdout),
        format!(
            "socket {}\ndata-dir {}\n",
            daemon.socket_path().display(),
            daemon.data_dir().display()
        )
    );

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn cli_flags_override_environment_and_xdg() {
    let dir = tempfile::tempdir().expect("temporary directory should be created");
    let root = dir.path();
    let flag_socket = root.join("flag.sock");
    let flag_data = root.join("flag-data");

    let decoy_env_socket = root.join("env.sock");
    let decoy_env_data = root.join("env-data");
    let decoy_xdg_runtime = root.join("xdg").join("runtime");
    let decoy_xdg_data = root.join("xdg").join("data");

    let output = run(TestCommand::binary("tessik")
        .expect("tessik CLI should be built")
        .env("TESSIK_SOCKET", &decoy_env_socket)
        .env("TESSIK_DATA_DIR", &decoy_env_data)
        .env("XDG_RUNTIME_DIR", &decoy_xdg_runtime)
        .env("XDG_DATA_HOME", &decoy_xdg_data)
        .arg("--socket")
        .arg(&flag_socket)
        .arg("--data-dir")
        .arg(&flag_data)
        .arg("paths"));
    assert!(
        output.status.success(),
        "`tessik --socket ... --data-dir ... paths` failed with {}; stderr: {}",
        output.status,
        text(&output.stderr)
    );
    assert_eq!(
        text(&output.stdout),
        format!(
            "socket {}\ndata-dir {}\n",
            flag_socket.display(),
            flag_data.display()
        ),
        "explicit flags must win over TESSIK_* and XDG variables"
    );
}

#[tokio::test]
async fn empty_environment_overrides_fall_through_to_xdg() {
    // Empty overrides count as unset, so a real child process must resolve the
    // XDG defaults instead of treating the empty value as a relative path.
    let dir = tempfile::tempdir().expect("temporary directory should be created");
    let root = dir.path();
    let xdg_runtime = root.join("run");
    let xdg_data = root.join("data");

    let output = run(TestCommand::binary("tessik")
        .expect("tessik CLI should be built")
        .env("TESSIK_SOCKET", "")
        .env("TESSIK_DATA_DIR", "")
        .env("XDG_RUNTIME_DIR", &xdg_runtime)
        .env("XDG_DATA_HOME", &xdg_data)
        .arg("paths"));
    assert!(
        output.status.success(),
        "`tessik paths` failed with {}; stderr: {}",
        output.status,
        text(&output.stderr)
    );
    assert_eq!(
        text(&output.stdout),
        format!(
            "socket {}\ndata-dir {}\n",
            xdg_runtime.join("tessik").join("tessikd.sock").display(),
            xdg_data.join("tessik").display()
        ),
        "empty TESSIK_* overrides must fall through to the XDG defaults"
    );
}

#[tokio::test]
async fn cli_rejects_relative_paths() {
    // `TestCommand` clears the environment, so nothing but the flag seeds the
    // socket path and the relative path has to be rejected on its own.
    let output = run(TestCommand::binary("tessik")
        .expect("tessik CLI should be built")
        .arg("--socket")
        .arg(Path::new("relative.sock"))
        .arg("paths"));
    assert!(
        !output.status.success(),
        "`tessik --socket relative.sock paths` unexpectedly succeeded with {}",
        output.status
    );
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("must be absolute"),
        "stderr should explain that the path must be absolute; got: {stderr}"
    );
}
