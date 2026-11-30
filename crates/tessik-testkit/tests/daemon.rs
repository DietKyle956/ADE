//! Black-box process tests for the `tessikd` walking skeleton.
//!
//! These tests spawn the real `tessikd` binary, connect the typed client over
//! a real Unix socket inside a temporary directory, and observe process status
//! and socket cleanup. They never reach into daemon internals.

use tessik_protocol::ContractVersion;
use tessik_testkit::TestDaemon;

#[tokio::test]
async fn daemon_serves_contract_version_over_unix_socket() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");
    let mut client = daemon.connect().await.expect("typed client should connect");

    let version = client
        .contract_version()
        .await
        .expect("contract.version should succeed");
    assert_eq!(
        version,
        ContractVersion {
            semver: "0.1.0".to_owned(),
            protocol_major: 1,
            min_client_major: 1,
            capabilities: Vec::new(),
        }
    );

    client.close().await.expect("client should close cleanly");
    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn daemon_shuts_down_cleanly_on_sigterm_and_removes_socket() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");
    let socket = daemon.socket_path().to_path_buf();

    let mut client = daemon.connect().await.expect("typed client should connect");
    client
        .contract_version()
        .await
        .expect("contract.version should succeed");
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
