//! Black-box tests for the testkit's own harness seams.
//!
//! Each test drives a real process through the public testkit API, so the
//! helpers are exercised exactly the way downstream black-box tests use them.

use std::path::{Path, PathBuf};

use tessik_testkit::{
    TestCommand, TestDaemon, TestDaemonConfig, TestkitError, binary, binary_or_override,
};

#[test]
fn test_command_only_passes_explicitly_configured_environment() {
    let output = TestCommand::from_path("/usr/bin/env")
        .env("TESSIK_TEST_MARKER", "1")
        .output()
        .expect("env should run");

    assert!(
        output.status.success(),
        "env exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("env stdout should be UTF-8");
    assert_eq!(
        stdout, "TESSIK_TEST_MARKER=1\n",
        "only the explicit variable should reach the child"
    );
}

#[test]
fn missing_binary_error_names_the_cargo_build_remedy() {
    let error = binary("tessik-definitely-not-a-binary").expect_err("binary should not exist");
    let message = error.to_string();
    assert!(
        message.contains("cargo build --workspace"),
        "expected the cargo build hint in {message:?}"
    );
}

#[test]
fn explicit_binary_override_takes_precedence_over_search() {
    let override_path = Path::new("/nonexistent/tessik");
    let error = binary_or_override("tessik", Some(override_path))
        .expect_err("nonexistent override should fail even though a real tessik exists");

    match error {
        TestkitError::MissingBinary { name, path } => {
            assert_eq!(name, "tessik");
            assert_eq!(path, override_path);
        }
        other => panic!("expected MissingBinary, got {other:?}"),
    }
}

#[tokio::test]
async fn cli_runner_runs_tessik_against_the_spawned_daemon() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");

    let output = daemon
        .cli()
        .expect("tessik CLI should be built")
        .arg("version")
        .output()
        .expect("tessik CLI should run");

    assert!(
        output.status.success(),
        "tessik exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("tessik stdout should be UTF-8");
    assert_eq!(
        stdout,
        "tessik 0.1.0\ncontract 0.1.0 (protocol 1, min client 1)\n"
    );

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn spawn_with_explicit_daemon_binary_override_starts_the_daemon() {
    let daemon_path = binary("tessikd").expect("tessikd should be built");
    let daemon = TestDaemon::spawn_with(TestDaemonConfig {
        daemon_binary: Some(daemon_path),
        cli_binary: None,
    })
    .await
    .expect("daemon should start from the explicit binary");

    assert!(daemon.pid() > 0, "spawned daemon should report a pid");
    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn spawn_with_missing_daemon_binary_override_reports_missing_binary() {
    let error = TestDaemon::spawn_with(TestDaemonConfig {
        daemon_binary: Some(PathBuf::from("/nonexistent/tessikd")),
        cli_binary: None,
    })
    .await
    .expect_err("nonexistent daemon override should fail");

    match error {
        TestkitError::MissingBinary { name, path } => {
            assert_eq!(name, "tessikd");
            assert_eq!(path, PathBuf::from("/nonexistent/tessikd"));
        }
        other => panic!("expected MissingBinary, got {other:?}"),
    }
}
