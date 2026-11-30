//! Raw NDJSON wire tests for the daemon's stable error responses.
//!
//! Every test writes literal bytes to a real Unix socket served by the real
//! `tessikd` binary and decodes the response line with the protocol types. No
//! mocks and no daemon internals are involved; these tests prove that the
//! error contract is observable on the wire and that the daemon keeps serving
//! after each failure.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use tessik_protocol::{ContractVersion, Response};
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
}

/// A syntactically valid `contract.version` request line.
fn contract_version_request(id: u64) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "contract.version",
        "params": {},
    })
    .to_string()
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

/// Asserts a response is a successful `contract.version` result for `id`.
fn assert_contract_version_success(response: &Response, id: u64) {
    assert_eq!(response.id, Some(id), "response id should echo the request");
    assert!(
        response.error.is_none(),
        "successful response must not carry an error: {response:?}"
    );
    let result = response
        .result
        .as_ref()
        .unwrap_or_else(|| panic!("successful response should carry a result: {response:?}"));
    let version: ContractVersion =
        serde_json::from_value(result.clone()).expect("contract.version result should deserialize");
    assert_eq!(version, ContractVersion::current());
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

    let mut client = daemon
        .connect()
        .await
        .expect("typed client should connect after the parse error");
    let version = client
        .contract_version()
        .await
        .expect("contract.version should succeed on a fresh connection");
    assert_eq!(version, ContractVersion::current());
    client.close().await.expect("client should close cleanly");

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
async fn raw_enumerated_unimplemented_method_returns_unknown_method() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");

    let mut connection = RawConnection::connect(daemon.socket_path()).await;
    let response = connection
        .round_trip(r#"{"jsonrpc":"2.0","id":3,"method":"gc","params":{}}"#)
        .await;
    assert_eq!(response.id, Some(3), "error should echo the request id");
    assert_wire_error(&response, -32601, "unknown_method");

    let follow_up = connection.round_trip(&contract_version_request(103)).await;
    assert_contract_version_success(&follow_up, 103);

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn raw_invalid_params_returns_invalid_params() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");

    let mut connection = RawConnection::connect(daemon.socket_path()).await;
    let response = connection
        .round_trip(
            r#"{"jsonrpc":"2.0","id":4,"method":"contract.version","params":{"unexpected":true}}"#,
        )
        .await;
    assert_eq!(response.id, Some(4), "error should echo the request id");
    assert_wire_error(&response, -32602, "invalid_params");

    let follow_up = connection.round_trip(&contract_version_request(104)).await;
    assert_contract_version_success(&follow_up, 104);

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
    assert_contract_version_success(
        &connection.round_trip(&contract_version_request(201)).await,
        201,
    );

    let unknown = connection
        .round_trip(r#"{"jsonrpc":"2.0","id":6,"method":"bogus.method","params":{}}"#)
        .await;
    assert_wire_error(&unknown, -32601, "unknown_method");
    assert_contract_version_success(
        &connection.round_trip(&contract_version_request(202)).await,
        202,
    );

    let unimplemented = connection
        .round_trip(r#"{"jsonrpc":"2.0","id":7,"method":"gc","params":{}}"#)
        .await;
    assert_wire_error(&unimplemented, -32601, "unknown_method");
    assert_contract_version_success(
        &connection.round_trip(&contract_version_request(203)).await,
        203,
    );

    let invalid_params = connection
        .round_trip(
            r#"{"jsonrpc":"2.0","id":8,"method":"contract.version","params":{"unexpected":true}}"#,
        )
        .await;
    assert_wire_error(&invalid_params, -32602, "invalid_params");
    assert_contract_version_success(
        &connection.round_trip(&contract_version_request(204)).await,
        204,
    );

    drop(connection);

    let mut client = daemon
        .connect()
        .await
        .expect("fresh typed client should connect after every error path");
    let version = client
        .contract_version()
        .await
        .expect("daemon should still serve contract.version");
    assert_eq!(version, ContractVersion::current());
    client.close().await.expect("client should close cleanly");

    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}
