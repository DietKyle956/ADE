//! Black-box tests for the frame-size limit at the daemon socket.
//!
//! Each test spawns the real `tessikd` binary and writes raw newline-delimited
//! bytes to its Unix socket, so the framing rules are observed exactly as a
//! misbehaving client would exercise them. Nothing here reaches into daemon
//! internals.

use std::time::Duration;

use tessik_protocol::{ContractVersion, MAX_FRAME_SIZE, Outcome, Response};
use tessik_testkit::TestDaemon;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

/// How long a test waits for the daemon to answer or close a connection.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);

/// The valid handshake request used as the payload of each frame under test.
const REQUEST: &str =
    r#"{"jsonrpc":"2.0","id":1,"method":"contract.version","params":{"client_protocol_major":1}}"#;

/// Reads one newline-delimited response, returning the raw bytes read.
async fn read_response_line(reader: &mut BufReader<UnixStream>) -> Vec<u8> {
    let mut line = Vec::new();
    tokio::time::timeout(RESPONSE_TIMEOUT, reader.read_until(b'\n', &mut line))
        .await
        .expect("daemon should answer or close within the budget")
        .expect("reading the response should not fail");
    line
}

/// Writes `body` plus the newline frame delimiter to a raw socket, flushes, and
/// reads one response line. Returns the reader (so the test can drop it) and
/// the raw response bytes.
async fn write_frame_and_read_response(
    mut stream: UnixStream,
    body: &[u8],
) -> (BufReader<UnixStream>, Vec<u8>) {
    stream
        .write_all(body)
        .await
        .expect("writing the frame body should succeed");
    stream
        .write_all(b"\n")
        .await
        .expect("writing the frame delimiter should succeed");
    stream.flush().await.expect("flushing should succeed");

    let mut reader = BufReader::new(stream);
    let response_line = read_response_line(&mut reader).await;
    (reader, response_line)
}

/// Proves the daemon survived a misbehaving raw connection by opening a fresh
/// typed connection and completing the `contract.version` handshake.
async fn assert_daemon_survives(daemon: &TestDaemon) {
    let client = daemon
        .connect()
        .await
        .expect("a fresh connection should still work");
    assert_eq!(client.version().clone(), ContractVersion::current());
    client.close().await.expect("client should close cleanly");
}

#[tokio::test]
async fn exactly_max_frame_is_accepted() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");
    let stream = UnixStream::connect(daemon.socket_path())
        .await
        .expect("raw socket should connect");

    // Pad the valid request with trailing spaces (legal JSON whitespace) so the
    // raw line, newline included, is exactly the limit rather than over it.
    let mut line = REQUEST.as_bytes().to_vec();
    while line.len() + 1 < MAX_FRAME_SIZE {
        line.push(b' ');
    }
    assert_eq!(line.len() + 1, MAX_FRAME_SIZE);

    let (reader, response_line) = write_frame_and_read_response(stream, &line).await;
    assert!(
        !response_line.is_empty(),
        "a frame at exactly the limit should be served"
    );
    let response: Response =
        serde_json::from_slice(&response_line).expect("response should be valid JSON");
    assert_eq!(response.id, Some(1));
    assert!(
        response.error.is_none(),
        "expected success, got {:?}",
        response.error
    );
    let result = response
        .result
        .expect("expected a contract.version result envelope");
    assert_eq!(
        result.get("status").and_then(serde_json::Value::as_str),
        Some("ok"),
        "expected an ok envelope, got {result:?}"
    );
    let envelope: Outcome<ContractVersion> =
        serde_json::from_value(result).expect("result should decode as an envelope");
    match envelope {
        Outcome::Ok { data } => assert_eq!(data, ContractVersion::current()),
        other => panic!("expected an ok envelope, got {other:?}"),
    }

    drop(reader);
    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn oversized_frame_with_recoverable_id_returns_frame_too_large_and_daemon_survives() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");
    let stream = UnixStream::connect(daemon.socket_path())
        .await
        .expect("raw socket should connect");

    // The id sits in the first few bytes, so it survives the 1 MiB cap, while
    // the padding string carries the line well past the limit.
    let padding = "a".repeat(MAX_FRAME_SIZE);
    let line = format!(
        r#"{{"jsonrpc":"2.0","id":7,"method":"contract.version","params":{{"client_protocol_major":1}},"pad":"{padding}"}}"#
    );
    assert!(line.len() + 1 > MAX_FRAME_SIZE);

    let (reader, response_line) = write_frame_and_read_response(stream, line.as_bytes()).await;
    assert!(
        !response_line.is_empty(),
        "an oversized frame with a recoverable id should still be answered"
    );
    let response: Response =
        serde_json::from_slice(&response_line).expect("response should be valid JSON");
    assert_eq!(response.id, Some(7));
    let error = response.error.expect("expected an error response");
    assert_eq!(error.code, -32001);
    assert_eq!(error.data["code"], "frame_too_large");

    drop(reader);

    assert_daemon_survives(&daemon).await;
    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn oversized_frame_without_recoverable_id_closes_connection_logs_and_daemon_survives() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");
    let stream = UnixStream::connect(daemon.socket_path())
        .await
        .expect("raw socket should connect");

    // No `id` member at all: there is nothing to answer, so the daemon may only
    // log and drop this connection.
    let padding = "a".repeat(MAX_FRAME_SIZE);
    let line = format!(
        r#"{{"jsonrpc":"2.0","method":"contract.version","params":{{"client_protocol_major":1}},"pad":"{padding}"}}"#
    );
    assert!(line.len() + 1 > MAX_FRAME_SIZE);

    let (reader, response_line) = write_frame_and_read_response(stream, line.as_bytes()).await;
    assert!(
        response_line.is_empty(),
        "an oversized frame without a recoverable id must close the connection \
         without a response, but read {:?}",
        String::from_utf8_lossy(&response_line)
    );
    drop(reader);

    let mut stderr = daemon.stderr().await;
    let mut waited = Duration::ZERO;
    while !stderr.contains("frame exceeds the 1 MiB limit") && waited < RESPONSE_TIMEOUT {
        tokio::time::sleep(Duration::from_millis(50)).await;
        waited += Duration::from_millis(50);
        stderr = daemon.stderr().await;
    }
    assert!(
        stderr.contains("frame exceeds the 1 MiB limit"),
        "expected the oversize log line, got {stderr:?}"
    );

    let mut client = daemon
        .connect()
        .await
        .expect("a fresh connection should still work");
    client
        .contract_version()
        .await
        .expect("daemon should survive one oversized frame");
    client.close().await.expect("client should close cleanly");
    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}
