//! Typed-client tests for the daemon's stable error responses.
//!
//! Each test drives the real `tessikd` binary through `tessik_protocol::Client`
//! over a real Unix socket. No mocks and no daemon internals are involved:
//! these tests prove that the typed surface preserves the stable code, the
//! human message, and the wire data, and that the same connection (and the
//! daemon itself) keeps serving afterwards.

use serde_json::json;
use tessik_protocol::{ErrorCode, MAX_FRAME_SIZE, Method};
use tessik_testkit::TestDaemon;

#[tokio::test]
async fn typed_client_surfaces_unknown_method_for_unimplemented_method() {
    let daemon = TestDaemon::spawn().await.expect("daemon should spawn");
    let mut client = daemon.connect().await.expect("client should connect");

    let error = client
        .request::<serde_json::Value>(Method::Gc, json!({}))
        .await
        .expect_err("enumerated but unimplemented method should fail");

    assert_eq!(error.code, ErrorCode::UnknownMethod);
    assert_eq!(error.code.as_str(), "unknown_method");
    assert_eq!(
        error.message, "method is not available yet: gc",
        "typed error should preserve the daemon's exact message"
    );
    assert_eq!(
        error.data,
        Some(json!({"code": "unknown_method"})),
        "wire data should carry the stable code"
    );

    client
        .contract_version()
        .await
        .expect("same client should still serve contract.version");

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn typed_client_surfaces_invalid_params_with_data() {
    let daemon = TestDaemon::spawn().await.expect("daemon should spawn");
    let mut client = daemon.connect().await.expect("client should connect");

    let error = client
        .request::<serde_json::Value>(Method::ContractVersion, json!({"unexpected": true}))
        .await
        .expect_err("non-empty params should be rejected");

    assert_eq!(error.code, ErrorCode::InvalidParams);
    assert_eq!(error.code.as_str(), "invalid_params");
    assert_eq!(
        error.message, "contract.version takes no parameters",
        "typed error should preserve the daemon's exact message"
    );
    assert_eq!(
        error.data,
        Some(json!({"code": "invalid_params"})),
        "wire data should carry the stable code"
    );

    client
        .contract_version()
        .await
        .expect("same client should still serve contract.version");

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn typed_client_maps_frame_too_large_and_daemon_survives() {
    let daemon = TestDaemon::spawn().await.expect("daemon should spawn");
    let mut client = daemon.connect().await.expect("client should connect");

    let error = client
        .request::<serde_json::Value>(
            Method::ContractVersion,
            json!({"padding": "a".repeat(MAX_FRAME_SIZE)}),
        )
        .await
        .expect_err("an oversized frame should be rejected");

    assert_eq!(error.code, ErrorCode::FrameTooLarge);
    assert_eq!(error.code.as_str(), "frame_too_large");
    assert_eq!(
        error.message, "frame exceeds the 1 MiB limit",
        "typed error should preserve the daemon's exact message"
    );
    assert_eq!(
        error.data,
        Some(json!({"code": "frame_too_large"})),
        "wire data should carry the stable code"
    );

    // The daemon closes the connection that sent the oversized frame, so the
    // surviving daemon must still accept and serve a fresh connection.
    let mut fresh = daemon
        .connect()
        .await
        .expect("daemon should accept a fresh connection after an oversized frame");
    fresh
        .contract_version()
        .await
        .expect("fresh connection should serve contract.version");
    fresh.close().await.expect("fresh client should close");

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn typed_client_error_preserves_wire_message_and_then_serves_contract_version() {
    let daemon = TestDaemon::spawn().await.expect("daemon should spawn");
    let mut client = daemon.connect().await.expect("client should connect");

    let error = client
        .request::<serde_json::Value>(Method::Gc, json!({}))
        .await
        .expect_err("unimplemented method should fail");

    assert_eq!(
        error.message, "method is not available yet: gc",
        "typed error should preserve the daemon's exact message"
    );

    client.close().await.expect("client should close");

    let mut fresh = daemon
        .connect()
        .await
        .expect("daemon should accept a fresh connection after close");
    fresh
        .contract_version()
        .await
        .expect("fresh connection should serve contract.version after close");

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}
