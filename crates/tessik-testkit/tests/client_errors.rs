//! Typed-client tests for the envelope contract.
//!
//! Each test drives the real `tessikd` binary through the typed client in
//! `tessik_protocol` over a real Unix socket. They prove that `connect`
//! negotiates the contract, that domain failures arrive as `Outcome` envelopes
//! in a successful JSON-RPC response, that protocol failures stay
//! `ProtocolError`s, and that the daemon keeps serving after either.

use serde_json::{Value, json};
use tessik_protocol::{ErrorCode, MAX_FRAME_SIZE, Method, Outcome};
use tessik_testkit::TestDaemon;

#[tokio::test]
async fn typed_client_returns_not_implemented_envelope_and_keeps_serving() {
    let daemon = TestDaemon::spawn().await.expect("daemon should spawn");
    let mut client = daemon.connect().await.expect("client should connect");

    let outcome = client
        .request::<Value>(Method::Gc, json!({}))
        .await
        .expect("a known method answers with an envelope, not a protocol error");

    assert!(
        outcome.is_error(),
        "an unimplemented method should report a domain failure: {outcome:?}"
    );
    match &outcome {
        Outcome::Error { error } => {
            assert_eq!(error.code, "not_implemented");
            assert!(
                !error.message.is_empty(),
                "the error envelope should explain itself"
            );
        }
        other => panic!("expected the error envelope, got {other:?}"),
    }

    let contract = client
        .contract_version()
        .await
        .expect("the same connection should still serve contract.version");
    assert_eq!(contract.protocol_major, 1);

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn typed_client_rejects_wrong_contract_version_params() {
    let daemon = TestDaemon::spawn().await.expect("daemon should spawn");
    let mut client = daemon.connect().await.expect("client should connect");

    let error = client
        .request::<Value>(Method::ContractVersion, json!({"unexpected": true}))
        .await
        .expect_err("params that do not match the method should fail");

    assert_eq!(error.code, ErrorCode::InvalidParams);

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn typed_client_maps_frame_too_large_and_daemon_accepts_fresh_connection() {
    let daemon = TestDaemon::spawn().await.expect("daemon should spawn");
    let mut client = daemon.connect().await.expect("client should connect");

    let error = client
        .request::<Value>(Method::Gc, json!({"padding": "a".repeat(MAX_FRAME_SIZE)}))
        .await
        .expect_err("an oversized frame should be rejected");

    assert_eq!(error.code, ErrorCode::FrameTooLarge);

    // The oversized frame is never served, and the daemon keeps accepting
    // fresh connections afterwards.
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
