//! Black-box process tests for the `tessik` CLI.
//!
//! These tests spawn the real `tessik` binary next to the real `tessikd`
//! daemon and assert observable bytes, exit codes, and stderr diagnostics.
//! They never reach into CLI internals.

use tessik_testkit::{TestCommand, TestDaemon};

/// Renders captured bytes for assertion messages.
fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[tokio::test]
async fn cli_version_prints_client_and_contract_versions() {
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
async fn version_flags_work_without_a_daemon() {
    for (program, expected) in [
        ("tessik", "tessik 0.1.0\n"),
        ("tessikd", "tessikd 0.1.0\n"),
        ("tessik-mcp", "tessik-mcp 0.1.0\n"),
    ] {
        let output = TestCommand::binary(program)
            .expect("binary should be built")
            .arg("--version")
            .output()
            .expect("process should run");
        assert!(
            output.status.success(),
            "`{program} --version` failed with {}; stderr: {}",
            output.status,
            text(&output.stderr)
        );
        assert_eq!(
            text(&output.stdout),
            expected,
            "`{program} --version` output"
        );
    }
}

#[tokio::test]
async fn cli_version_reports_daemon_unavailable() {
    let dir = tempfile::tempdir().expect("temporary directory should be created");
    let socket = dir.path().join("missing.sock");

    let output = TestCommand::binary("tessik")
        .expect("tessik CLI should be built")
        .arg("--socket")
        .arg(&socket)
        .arg("version")
        .output()
        .expect("tessik CLI should run");

    assert!(
        !output.status.success(),
        "`tessik version` unexpectedly succeeded with {}",
        output.status
    );
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("daemon_unavailable"),
        "stderr should name the stable daemon_unavailable code; got: {stderr}"
    );
}

#[tokio::test]
async fn cli_version_requires_a_socket() {
    let output = TestCommand::binary("tessik")
        .expect("tessik CLI should be built")
        .arg("version")
        .output()
        .expect("tessik CLI should run");

    assert!(
        !output.status.success(),
        "`tessik version` without a socket unexpectedly succeeded with {}",
        output.status
    );
    let stderr = text(&output.stderr);
    assert!(
        !stderr.trim().is_empty(),
        "`tessik version` without a socket should print a usage diagnostic to stderr"
    );
}
