//! Black-box process tests for the `tessikd` walking skeleton.
//!
//! These tests spawn the real `tessikd` binary, connect the typed client over
//! a real Unix socket inside a temporary directory, and observe process status
//! and socket cleanup. They never reach into daemon internals.

use tessik_protocol::ContractVersion;
use tessik_testkit::TestDaemon;

/// Asserts the client negotiated the literal contract values this build
/// serves.
fn assert_literal_contract_version(version: &ContractVersion) {
    assert_eq!(version.semver, "0.1.0", "unexpected contract semver");
    assert_eq!(version.protocol_major, 1, "unexpected protocol major");
    assert_eq!(
        version.min_client_major, 1,
        "unexpected minimum client major"
    );
    assert!(
        version.capabilities.is_empty(),
        "unexpected capabilities: {:?}",
        version.capabilities
    );
}

#[tokio::test]
async fn daemon_serves_contract_version_over_unix_socket() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");
    let client = daemon.connect().await.expect("typed client should connect");

    assert_literal_contract_version(client.version());

    client.close().await.expect("client should close cleanly");
    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn walking_skeleton_process_flow() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");
    let socket = daemon.socket_path().to_path_buf();

    let client = daemon.connect().await.expect("typed client should connect");
    assert_literal_contract_version(client.version());
    client.close().await.expect("client should close cleanly");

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
    assert!(
        stdout.contains("tessik 0.1.0"),
        "missing client version line in {stdout:?}"
    );
    assert!(
        stdout.contains("contract 0.1.0 (protocol 1, min client 1)"),
        "missing contract version line in {stdout:?}"
    );

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
    assert!(
        !socket.exists(),
        "daemon left its socket behind at {}",
        socket.display()
    );
}

#[tokio::test]
async fn daemon_shuts_down_cleanly_on_sigterm_and_removes_socket() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");
    let socket = daemon.socket_path().to_path_buf();

    let client = daemon.connect().await.expect("typed client should connect");
    assert_literal_contract_version(client.version());
    client.close().await.expect("client should close cleanly");

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
    assert!(
        !socket.exists(),
        "daemon left its socket behind at {}",
        socket.display()
    );
}
