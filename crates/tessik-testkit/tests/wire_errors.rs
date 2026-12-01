//! Raw NDJSON wire tests for the daemon's result envelope and handshake.
//!
//! Every test writes literal bytes to a real Unix socket served by the real
//! `tessikd` binary and decodes the response line with the protocol types. No
//! mocks and no daemon internals are involved; these tests prove that the
//! envelope and version-negotiation contract is observable on the wire and
//! that the daemon keeps serving after each failure.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use tessik_protocol::method::{ALL_METHODS, Method};
use tessik_protocol::{ContractVersion, Outcome, Response};
use tessik_testkit::TestDaemon;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

/// How long a single request/response exchange may take.
const WIRE_TIMEOUT: Duration = Duration::from_secs(5);

/// A raw byte-level connection: the test writes lines and reads lines itself.
struct RawConnection {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

impl RawConnection {
    async fn connect(socket: &Path) -> Self {
        let stream = UnixStream::connect(socket)
            .await
            .expect("raw connection should connect to the daemon socket");
        let (read_half, write_half) = stream.into_split();
        Self {
            reader: BufReader::new(read_half),
            writer: write_half,
        }
    }

    /// Writes exactly `line` followed by one newline.
    async fn send_line(&mut self, line: &str) {
        let mut bytes = line.as_bytes().to_vec();
        bytes.push(b'\n');
        self.writer
            .write_all(&bytes)
            .await
            .expect("raw line should be written");
        self.writer
            .flush()
            .await
            .expect("raw line should be flushed");
    }

    /// Reads one newline-delimited response line and decodes it.
    async fn read_response(&mut self) -> Response {
        let mut line = String::new();
        let read = tokio::time::timeout(WIRE_TIMEOUT, self.reader.read_line(&mut line))
            .await
            .expect("daemon should answer within the timeout")
            .expect("response line should be readable");
        assert!(read > 0, "daemon closed the connection with no response");
        serde_json::from_str(&line).expect("response should be valid JSON")
    }

    async fn round_trip(&mut self, line: &str) -> Response {
        self.send_line(line).await;
        self.read_response().await
    }

    /// Sends a compatible handshake and asserts it negotiated the connection.
    async fn negotiate(&mut self, id: u64) {
        let response = self.round_trip(&contract_version_request(id)).await;
        assert_contract_version_success(&response, id);
    }
}

/// A request line carrying `params`.
fn request_line(id: u64, method: &str, params: Value) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
    .to_string()
}

/// A compatible `contract.version` request line.
fn contract_version_request(id: u64) -> String {
    request_line(
        id,
        "contract.version",
        json!({ "client_protocol_major": 1 }),
    )
}

/// A `session.create` request line; any known method works for negotiation
/// checks.
fn session_create_request(id: u64) -> String {
    request_line(id, "session.create", json!({}))
}

/// Asserts a response is an error carrying the expected JSON-RPC code and the
/// stable `data.code` identifier.
fn assert_wire_error(response: &Response, jsonrpc_code: i64, data_code: &str) -> String {
    assert!(
        response.result.is_none(),
        "error response must not carry a result: {response:?}"
    );
    let error = response
        .error
        .as_ref()
        .unwrap_or_else(|| panic!("response should have an error member: {response:?}"));
    assert_eq!(
        error.code, jsonrpc_code,
        "unexpected JSON-RPC code: {error:?}"
    );
    assert_eq!(
        error.data.get("code").and_then(Value::as_str),
        Some(data_code),
        "unexpected data.code: {error:?}"
    );
    error.message.clone()
}

/// Asserts a response is an error carrying the version-mismatch JSON-RPC code,
/// the stable code, and the daemon's own protocol version fields.
fn assert_version_mismatch(response: &Response, id: u64) {
    assert_eq!(response.id, Some(id), "error should echo the request id");
    assert_wire_error(response, -32002, "version_mismatch");
    let error = response
        .error
        .as_ref()
        .expect("version mismatch should have an error member");
    assert_eq!(
        error.data.get("semver").and_then(Value::as_str),
        Some("0.1.0"),
        "unexpected data.semver: {error:?}"
    );
    assert_eq!(
        error.data.get("protocol_major").and_then(Value::as_u64),
        Some(1),
        "unexpected data.protocol_major: {error:?}"
    );
    assert_eq!(
        error.data.get("min_client_major").and_then(Value::as_u64),
        Some(1),
        "unexpected data.min_client_major: {error:?}"
    );
}

/// Asserts a decoded contract version carries the literal values this build
/// serves on the wire.
fn assert_literal_contract_version(version: &ContractVersion) {
    assert_eq!(version.semver, "0.1.0", "unexpected contract semver");
    assert_eq!(version.protocol_major, 1, "unexpected protocol major");
    assert_eq!(
        version.min_client_major, 1,
        "unexpected minimum client major"
    );
    assert_eq!(
        version.capabilities,
        vec!["environment".to_owned()],
        "unexpected capabilities"
    );
}

/// Asserts a response is a successful handshake whose `result` is an `ok`
/// envelope carrying the literal contract version fields.
fn assert_contract_version_success(response: &Response, id: u64) -> ContractVersion {
    assert_eq!(response.id, Some(id), "response id should echo the request");
    assert!(
        response.error.is_none(),
        "successful response must not carry an error: {response:?}"
    );
    let result = response
        .result
        .as_ref()
        .unwrap_or_else(|| panic!("successful response should carry a result: {response:?}"));
    assert_eq!(
        result.get("status").and_then(Value::as_str),
        Some("ok"),
        "handshake result should be an ok envelope: {result:?}"
    );
    let envelope: Outcome<ContractVersion> = serde_json::from_value(result.clone())
        .expect("handshake result should decode as an envelope");
    match envelope {
        Outcome::Ok { data } => {
            assert_literal_contract_version(&data);
            data
        }
        other => panic!("expected an ok envelope, got {other:?}"),
    }
}

/// Asserts a response is a successful JSON-RPC response whose `result` is an
/// `error` envelope naming `method` as not implemented.
fn assert_not_implemented(response: &Response, id: u64, method: &str) {
    assert_eq!(response.id, Some(id), "response id should echo the request");
    assert!(
        response.error.is_none(),
        "an unimplemented method is a domain outcome, not a JSON-RPC error: {response:?}"
    );
    let result = response
        .result
        .as_ref()
        .unwrap_or_else(|| panic!("successful response should carry a result: {response:?}"));
    assert_eq!(
        result.get("status").and_then(Value::as_str),
        Some("error"),
        "unimplemented result should be an error envelope: {result:?}"
    );
    let error = result
        .get("error")
        .unwrap_or_else(|| panic!("error envelope should carry an error member: {result:?}"));
    assert_eq!(
        error.get("code").and_then(Value::as_str),
        Some("not_implemented"),
        "unexpected domain error code: {error:?}"
    );
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("domain error should carry a message: {error:?}"));
    assert!(
        message.contains(method),
        "error message should name {method:?}, got {message:?}"
    );
}

#[tokio::test]
async fn raw_handshake_returns_ok_envelope_and_repeats_are_allowed() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");

    let mut connection = RawConnection::connect(daemon.socket_path()).await;
    let first = connection.round_trip(&contract_version_request(10)).await;
    assert_contract_version_success(&first, 10);

    let repeated = connection.round_trip(&contract_version_request(11)).await;
    assert_contract_version_success(&repeated, 11);

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn raw_malformed_json_returns_parse_error_and_daemon_keeps_serving() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");

    let mut connection = RawConnection::connect(daemon.socket_path()).await;
    let response = connection
        .round_trip(r#"{"jsonrpc":"2.0","id":1,"method":"#)
        .await;
    assert_eq!(response.id, None, "parse errors carry a null id");
    assert_wire_error(&response, -32700, "parse_error");

    let follow_up = connection.round_trip(&contract_version_request(101)).await;
    assert_contract_version_success(&follow_up, 101);

    let client = daemon
        .connect()
        .await
        .expect("typed client should connect after the parse error");
    assert_literal_contract_version(client.version());
    client.close().await;

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn raw_unrecognized_method_returns_unknown_method() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");

    let mut connection = RawConnection::connect(daemon.socket_path()).await;
    let response = connection
        .round_trip(r#"{"jsonrpc":"2.0","id":2,"method":"bogus.method","params":{}}"#)
        .await;
    assert_eq!(response.id, Some(2), "error should echo the request id");
    let message = assert_wire_error(&response, -32601, "unknown_method");
    assert!(
        message.contains("bogus.method"),
        "error message should name the bad method, got {message:?}"
    );

    let follow_up = connection.round_trip(&contract_version_request(102)).await;
    assert_contract_version_success(&follow_up, 102);

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn raw_known_method_before_handshake_returns_version_mismatch() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");

    let mut connection = RawConnection::connect(daemon.socket_path()).await;
    let response = connection.round_trip(&session_create_request(3)).await;
    assert_version_mismatch(&response, 3);

    let unknown = connection
        .round_trip(r#"{"jsonrpc":"2.0","id":4,"method":"bogus.method","params":{}}"#)
        .await;
    assert_wire_error(&unknown, -32601, "unknown_method");

    let follow_up = connection.round_trip(&contract_version_request(103)).await;
    assert_contract_version_success(&follow_up, 103);

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn raw_every_known_method_except_contract_version_before_handshake_is_version_mismatch() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");

    let mut connection = RawConnection::connect(daemon.socket_path()).await;
    let mut id = 50;
    for method in ALL_METHODS
        .into_iter()
        .filter(|method| *method != Method::ContractVersion)
    {
        let response = connection
            .round_trip(&request_line(id, method.as_str(), json!({})))
            .await;
        assert_version_mismatch(&response, id);
        id += 1;
    }

    let follow_up = connection.round_trip(&contract_version_request(id)).await;
    assert_contract_version_success(&follow_up, id);

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn raw_bad_handshake_params_return_invalid_params_and_leave_unnegotiated() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");

    let mut connection = RawConnection::connect(daemon.socket_path()).await;
    let cases = [
        json!({}),
        json!({ "client_protocol_major": "1" }),
        json!({ "unexpected": true }),
        json!({ "client_protocol_major": 1, "extra": true }),
    ];
    for (index, params) in cases.into_iter().enumerate() {
        let id = 20 + index as u64;
        let response = connection
            .round_trip(&request_line(id, "contract.version", params))
            .await;
        assert_eq!(response.id, Some(id), "error should echo the request id");
        let message = assert_wire_error(&response, -32602, "invalid_params");
        assert!(
            message.contains("client_protocol_major"),
            "invalid params message should name the field, got {message:?}"
        );
    }

    let still_unnegotiated = connection.round_trip(&session_create_request(29)).await;
    assert_version_mismatch(&still_unnegotiated, 29);

    let follow_up = connection.round_trip(&contract_version_request(104)).await;
    assert_contract_version_success(&follow_up, 104);

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn raw_incompatible_major_returns_version_mismatch_and_leaves_unnegotiated() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");

    for (index, major) in [0_u32, 2_u32].into_iter().enumerate() {
        let mut connection = RawConnection::connect(daemon.socket_path()).await;
        let id = 30 + index as u64;
        let response = connection
            .round_trip(&request_line(
                id,
                "contract.version",
                json!({ "client_protocol_major": major }),
            ))
            .await;
        assert_version_mismatch(&response, id);

        let still_unnegotiated = connection
            .round_trip(&session_create_request(id + 10))
            .await;
        assert_version_mismatch(&still_unnegotiated, id + 10);

        let follow_up = connection
            .round_trip(&contract_version_request(id + 20))
            .await;
        assert_contract_version_success(&follow_up, id + 20);
    }

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn raw_enumerated_method_after_handshake_returns_not_implemented_envelope() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");

    let mut connection = RawConnection::connect(daemon.socket_path()).await;
    connection.negotiate(40).await;

    let gc = connection
        .round_trip(r#"{"jsonrpc":"2.0","id":41,"method":"gc","params":{}}"#)
        .await;
    assert_not_implemented(&gc, 41, "gc");

    // `session.create` is routed now that Environments exist, so this checks a
    // method the build still leaves unimplemented.
    let snapshot = connection
        .round_trip(&request_line(42, "snapshot.list", json!({})))
        .await;
    assert_not_implemented(&snapshot, 42, "snapshot.list");

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn daemon_survives_every_raw_error_path() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");

    let mut connection = RawConnection::connect(daemon.socket_path()).await;

    let malformed = connection
        .round_trip(r#"{"jsonrpc":"2.0","id":5,"method":"#)
        .await;
    assert_eq!(malformed.id, None);
    assert_wire_error(&malformed, -32700, "parse_error");

    let unknown = connection
        .round_trip(r#"{"jsonrpc":"2.0","id":6,"method":"bogus.method","params":{}}"#)
        .await;
    assert_wire_error(&unknown, -32601, "unknown_method");

    let unnegotiated = connection.round_trip(&session_create_request(7)).await;
    assert_version_mismatch(&unnegotiated, 7);

    let invalid_params = connection
        .round_trip(
            r#"{"jsonrpc":"2.0","id":8,"method":"contract.version","params":{"unexpected":true}}"#,
        )
        .await;
    assert_wire_error(&invalid_params, -32602, "invalid_params");

    connection.negotiate(201).await;

    let unimplemented = connection
        .round_trip(r#"{"jsonrpc":"2.0","id":9,"method":"gc","params":{}}"#)
        .await;
    assert_not_implemented(&unimplemented, 9, "gc");

    drop(connection);

    let client = daemon
        .connect()
        .await
        .expect("fresh typed client should connect after every error path");
    assert_literal_contract_version(client.version());
    client.close().await;

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}
