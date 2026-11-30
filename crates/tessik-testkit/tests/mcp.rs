//! Black-box process tests for the `tessik-mcp` walking skeleton.
//!
//! These tests run the real binary and observe only process status, stdout,
//! and stderr. The MCP stdio server is not implemented in this build, so every
//! invocation except `--version` must fail with a clear usage diagnostic.

use std::process::{Command, Output};

use tessik_testkit::binary;

fn run(args: &[&str]) -> Output {
    let path = binary("tessik-mcp").expect("tessik-mcp binary should be built");
    Command::new(path)
        .args(args)
        .output()
        .expect("tessik-mcp should run")
}

#[test]
fn mcp_version_prints_package_version() {
    let output = run(&["--version"]);

    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"tessik-mcp 0.1.0\n");
}

#[test]
fn mcp_without_version_exits_two() {
    let output = run(&[]);

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.trim().is_empty(), "expected a diagnostic on stderr");
    let diagnostic = stderr.to_lowercase();
    assert!(
        diagnostic.contains("--version"),
        "stderr should point at --version: {stderr}"
    );
    assert!(
        diagnostic.contains("not implemented"),
        "stderr should say the stdio server is not implemented: {stderr}"
    );
}

#[test]
fn mcp_rejects_other_invocations_exits_two() {
    let output = run(&["--help"]);

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.trim().is_empty(), "expected a diagnostic on stderr");
    let diagnostic = stderr.to_lowercase();
    assert!(
        diagnostic.contains("--version"),
        "stderr should point at --version: {stderr}"
    );
}
