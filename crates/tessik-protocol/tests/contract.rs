//! The result envelope and the version handshake every surface depends on.
//!
//! Expected JSON and versions are written literally from the wire contract, not
//! recomputed with the code under test. The client tests run against a
//! scripted peer speaking the public wire types on a real Unix socket; no
//! daemon binary or daemon internals are involved.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use tessik_protocol::{
    Client, ContractVersion, ContractVersionParams, ErrorCode, Method, NOT_IMPLEMENTED, Outcome,
    ProtocolError, Request, Response, ToolError, read_frame, write_frame,
};
use tokio::io::BufReader;
use tokio::net::UnixListener;

// ---------------------------------------------------------------------------
// Envelope serialization and decoding.
// ---------------------------------------------------------------------------

#[test]
fn ok_outcome_serializes_with_its_status_and_data() {
    let outcome: Outcome<Value> = Outcome::ok(json!({"session": "s-1", "count": 2}));

    assert_eq!(
        serde_json::to_value(&outcome).unwrap(),
        json!({"status": "ok", "data": {"session": "s-1", "count": 2}})
    );
}

#[test]
fn degraded_outcome_serializes_with_its_status_and_data() {
    let outcome: Outcome<Value> = Outcome::degraded(json!({"artifacts": ["a-1"]}));

    assert_eq!(
        serde_json::to_value(&outcome).unwrap(),
        json!({"status": "degraded", "data": {"artifacts": ["a-1"]}})
    );
}

#[test]
fn error_outcome_serializes_its_code_message_and_data() {
    let outcome: Outcome<Value> = Outcome::error(ToolError::with_data(
        "unknown_tool",
        "no tool named nope",
        json!({"tool": "nope"}),
    ));

    assert_eq!(
        serde_json::to_value(&outcome).unwrap(),
        json!({
            "status": "error",
            "error": {
                "code": "unknown_tool",
                "message": "no tool named nope",
                "data": {"tool": "nope"},
            },
        })
    );
}

#[test]
fn error_outcome_without_data_omits_the_data_key() {
    let outcome: Outcome<Value> =
        Outcome::error(ToolError::new(NOT_IMPLEMENTED, "gc is not implemented"));

    assert_eq!(
        serde_json::to_value(&outcome).unwrap(),
        json!({
            "status": "error",
            "error": {
                "code": "not_implemented",
                "message": "gc is not implemented",
            },
        })
    );
}

#[test]
fn error_outcome_decodes_code_message_and_data() {
    let outcome: Outcome<Value> = serde_json::from_value(json!({
        "status": "error",
        "error": {
            "code": "unknown_session",
            "message": "no session s-9",
            "data": {"session": "s-9"},
        },
    }))
    .unwrap();

    match outcome {
        Outcome::Error { error } => {
            assert_eq!(error.code, "unknown_session");
            assert_eq!(error.message, "no session s-9");
            assert_eq!(error.data, Some(json!({"session": "s-9"})));
        }
        other => panic!("expected an error envelope, got {other:?}"),
    }
}

#[test]
fn tool_error_decodes_with_and_without_data() {
    let detailed: ToolError = serde_json::from_value(json!({
        "code": "unknown_tool",
        "message": "no tool named nope",
        "data": {"tool": "nope"},
    }))
    .unwrap();
    assert_eq!(detailed.code, "unknown_tool");
    assert_eq!(detailed.message, "no tool named nope");
    assert_eq!(detailed.data, Some(json!({"tool": "nope"})));

    let bare: ToolError = serde_json::from_value(json!({
        "code": "not_implemented",
        "message": "gc is not implemented",
    }))
    .unwrap();
    assert_eq!(bare.code, "not_implemented");
    assert_eq!(bare.message, "gc is not implemented");
    assert_eq!(bare.data, None);
}

#[test]
fn only_the_error_variant_reports_is_error() {
    let ok: Outcome<Value> = Outcome::ok(json!({}));
    let degraded: Outcome<Value> = Outcome::degraded(json!({}));
    let error: Outcome<Value> = Outcome::error(ToolError::new("unknown_tool", "nope"));

    assert!(!ok.is_error());
    assert!(!degraded.is_error());
    assert!(error.is_error());
}

#[test]
fn into_data_unwraps_ok_and_degraded_and_returns_the_domain_error() {
    let ok: Outcome<Value> = Outcome::ok(json!({"session": "s-1"}));
    let degraded: Outcome<Value> = Outcome::degraded(json!({"session": "s-1"}));
    let error: Outcome<Value> = Outcome::error(ToolError::new("unknown_tool", "nope"));

    assert_eq!(ok.into_data(), Ok(json!({"session": "s-1"})));
    assert_eq!(degraded.into_data(), Ok(json!({"session": "s-1"})));
    assert_eq!(
        error.into_data(),
        Err(ToolError::new("unknown_tool", "nope"))
    );
}

// ---------------------------------------------------------------------------
// Contract version rules.
// ---------------------------------------------------------------------------

#[test]
fn current_version_accepts_only_the_current_major() {
    let version = ContractVersion::current();

    assert!(!version.accepts_client_major(0));
    assert!(version.accepts_client_major(1));
    assert!(!version.accepts_client_major(2));
}

#[test]
fn a_version_accepts_every_major_inside_its_range() {
    let version = ContractVersion {
        semver: "9.9.9".to_owned(),
        protocol_major: 3,
        min_client_major: 2,
        capabilities: Vec::new(),
    };

    assert!(!version.accepts_client_major(1));
    assert!(version.accepts_client_major(2));
    assert!(version.accepts_client_major(3));
    assert!(!version.accepts_client_major(4));
}

#[test]
fn mismatch_data_is_the_daemon_version_fields() {
    let version = ContractVersion {
        semver: "1.2.3".to_owned(),
        protocol_major: 3,
        min_client_major: 2,
        capabilities: vec!["snapshots".to_owned()],
    };

    assert_eq!(
        version.mismatch_data(),
        json!({"semver": "1.2.3", "protocol_major": 3, "min_client_major": 2})
    );
}

#[test]
fn handshake_params_serialize_the_client_major() {
    assert_eq!(
        serde_json::to_value(ContractVersionParams::new(1)).unwrap(),
        json!({"client_protocol_major": 1})
    );
}

// ---------------------------------------------------------------------------
// Typed client over a scripted peer.
// ---------------------------------------------------------------------------

/// A single-connection Unix socket peer that answers each frame with a
/// scripted response produced by the handler.
struct FakePeer {
    dir: PathBuf,
    socket: PathBuf,
    task: tokio::task::JoinHandle<()>,
}

impl FakePeer {
    fn spawn<F>(handler: F) -> Self
    where
        F: Fn(Request) -> Response + Send + 'static,
    {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "tessik-contract-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();

        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("peer should accept");
            let mut peer = BufReader::new(stream);
            while let Ok(Some(bytes)) = read_frame(&mut peer).await {
                let request: Request =
                    serde_json::from_slice(&bytes).expect("request should decode");
                let response = handler(request);
                if write_frame(&mut peer, &response).await.is_err() {
                    break;
                }
            }
        });

        Self { dir, socket, task }
    }

    async fn connect(&self) -> Result<Client, ProtocolError> {
        Client::connect(&self.socket).await
    }

    async fn finish(self) {
        self.task.await.expect("peer task should complete");
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn daemon_version() -> Value {
    json!({
        "semver": "0.1.0",
        "protocol_major": 1,
        "min_client_major": 1,
        "capabilities": [],
    })
}

#[tokio::test]
async fn connect_negotiates_the_contract_version_first_and_caches_it() {
    let peer = FakePeer::spawn(|request| {
        assert_eq!(request.id, 1);
        assert_eq!(request.method, "contract.version");
        assert_eq!(request.params, json!({"client_protocol_major": 1}));
        Response::success(
            request.id,
            json!({"status": "ok", "data": {
                "semver": "9.9.9",
                "protocol_major": 1,
                "min_client_major": 1,
                "capabilities": ["tools"],
            }}),
        )
    });

    let client = peer.connect().await.expect("handshake should succeed");

    assert_eq!(
        client.version(),
        &ContractVersion {
            semver: "9.9.9".to_owned(),
            protocol_major: 1,
            min_client_major: 1,
            capabilities: vec!["tools".to_owned()],
        }
    );

    client.close().await.expect("client should close");
    peer.finish().await;
}

#[tokio::test]
async fn connect_accepts_a_degraded_version_envelope() {
    let peer = FakePeer::spawn(|request| {
        Response::success(
            request.id,
            json!({"status": "degraded", "data": daemon_version()}),
        )
    });

    let client = peer
        .connect()
        .await
        .expect("a degraded version still negotiates");

    assert_eq!(client.version().semver, "0.1.0");
    assert_eq!(client.version().protocol_major, 1);
    assert_eq!(client.version().min_client_major, 1);

    client.close().await.expect("client should close");
    peer.finish().await;
}

#[tokio::test]
async fn connect_rejects_a_version_that_does_not_accept_the_client_major() {
    let peer = FakePeer::spawn(|request| {
        Response::success(
            request.id,
            json!({"status": "ok", "data": {
                "semver": "2.0.0",
                "protocol_major": 3,
                "min_client_major": 2,
                "capabilities": [],
            }}),
        )
    });

    let error = peer
        .connect()
        .await
        .expect_err("handshake should be refused");

    assert_eq!(error.code, ErrorCode::VersionMismatch);
    assert!(
        error.message.contains("2.0.0"),
        "message should name the daemon semver, got {:?}",
        error.message
    );
    assert!(
        error.message.contains("2..=3"),
        "message should name the accepted major range, got {:?}",
        error.message
    );
    assert_eq!(
        error.data,
        Some(json!({"semver": "2.0.0", "protocol_major": 3, "min_client_major": 2}))
    );

    peer.finish().await;
}

#[tokio::test]
async fn connect_propagates_a_daemon_sent_version_mismatch() {
    let peer = FakePeer::spawn(|request| {
        Response::error_with_data(
            Some(request.id),
            ErrorCode::VersionMismatch,
            "daemon speaks protocol 3",
            json!({"semver": "2.0.0", "protocol_major": 3, "min_client_major": 2}),
        )
    });

    let error = peer
        .connect()
        .await
        .expect_err("handshake should be refused");

    assert_eq!(error.code, ErrorCode::VersionMismatch);
    assert_eq!(error.message, "daemon speaks protocol 3");
    assert_eq!(
        error.data,
        Some(json!({
            "semver": "2.0.0",
            "protocol_major": 3,
            "min_client_major": 2,
            "code": "version_mismatch",
        }))
    );

    peer.finish().await;
}

#[tokio::test]
async fn request_decodes_an_error_envelope_without_a_protocol_error() {
    let peer = FakePeer::spawn(|request| match request.method.as_str() {
        "contract.version" => Response::success(
            request.id,
            json!({"status": "ok", "data": daemon_version()}),
        ),
        "gc" => Response::success(
            request.id,
            json!({
                "status": "error",
                "error": {
                    "code": "not_implemented",
                    "message": "gc is not implemented",
                },
            }),
        ),
        other => panic!("unexpected method {other}"),
    });

    let mut client = peer.connect().await.expect("handshake should succeed");

    let outcome: Outcome<Value> = client
        .request(Method::Gc, json!({}))
        .await
        .expect("an error envelope is still a successful RPC");

    assert_eq!(
        outcome,
        Outcome::error(ToolError::new(NOT_IMPLEMENTED, "gc is not implemented"))
    );
    assert!(outcome.is_error());

    client.close().await.expect("client should close");
    peer.finish().await;
}

#[tokio::test]
async fn contract_version_turns_an_error_envelope_into_a_version_mismatch() {
    let peer = FakePeer::spawn(|request| match request.id {
        1 => Response::success(
            request.id,
            json!({"status": "ok", "data": daemon_version()}),
        ),
        _ => Response::success(
            request.id,
            json!({
                "status": "error",
                "error": {
                    "code": "not_implemented",
                    "message": "probe unavailable",
                    "data": {"retry": false},
                },
            }),
        ),
    });

    let mut client = peer.connect().await.expect("handshake should succeed");

    let error = client
        .contract_version()
        .await
        .expect_err("an error envelope cannot be negotiated");

    assert_eq!(error.code, ErrorCode::VersionMismatch);
    assert_eq!(error.message, "not_implemented: probe unavailable");
    assert_eq!(error.data, Some(json!({"retry": false})));

    client.close().await.expect("client should close");
    peer.finish().await;
}

#[tokio::test]
async fn contract_version_probes_with_the_client_major_and_keeps_the_cached_version() {
    let peer = FakePeer::spawn(|request| {
        assert_eq!(request.method, "contract.version");
        assert_eq!(request.params, json!({"client_protocol_major": 1}));
        let semver = match request.id {
            1 => "1.0.0",
            2 => "1.0.1",
            other => panic!("unexpected request id {other}"),
        };
        Response::success(
            request.id,
            json!({"status": "ok", "data": {
                "semver": semver,
                "protocol_major": 1,
                "min_client_major": 1,
                "capabilities": [],
            }}),
        )
    });

    let mut client = peer.connect().await.expect("handshake should succeed");
    assert_eq!(client.version().semver, "1.0.0");

    let probed = client
        .contract_version()
        .await
        .expect("a fresh probe should succeed");

    assert_eq!(probed.semver, "1.0.1");
    assert_eq!(client.version().semver, "1.0.0");

    client.close().await.expect("client should close");
    peer.finish().await;
}
