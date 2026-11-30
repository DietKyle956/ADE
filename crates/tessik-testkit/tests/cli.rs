//! Black-box process tests for the `tessik` CLI.
//!
//! These tests spawn the real `tessik` binary next to the real `tessikd`
//! daemon and assert observable bytes, exit codes, and stderr diagnostics.
//! They never reach into CLI internals.

use std::ffi::OsStr;
use std::process::{Output, Stdio};

use tessik_testkit::{TestDaemon, binary};
use tokio::process::Command;

/// Runs a compiled binary with `args`, capturing stdout and stderr.
async fn run(program: &str, args: &[&OsStr]) -> Output {
    let binary = binary(program).expect("binary should be built");
    Command::new(binary)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .expect("process should run")
}

/// Renders captured bytes for assertion messages.
fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[tokio::test]
async fn cli_version_prints_client_and_contract_versions() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");

    let output = run(
        "tessik",
        &[
            OsStr::new("--socket"),
            daemon.socket_path().as_os_str(),
            OsStr::new("version"),
        ],
    )
    .await;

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
        let output = run(program, &[OsStr::new("--version")]).await;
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

    let output = run(
        "tessik",
        &[
            OsStr::new("--socket"),
            socket.as_os_str(),
            OsStr::new("version"),
        ],
    )
    .await;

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
    let output = run("tessik", &[OsStr::new("version")]).await;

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
