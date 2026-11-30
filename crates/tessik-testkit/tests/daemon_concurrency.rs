//! Black-box tests for concurrent, multiplexed dispatch on one connection.
//!
//! Each test spawns the real `tessikd` binary and speaks raw newline-delimited
//! frames on real Unix sockets, so pipelining, ordering, and connection
//! isolation are observed exactly as a client would see them. Nothing here
//! reaches into daemon internals.

use std::time::Duration;

use serde_json::json;
use tessik_protocol::{ContractVersion, Method, Request, Response, read_frame, write_frame};
use tessik_testkit::TestDaemon;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::time::timeout;

/// How long a test waits for a response before treating the daemon as stuck.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);

/// A raw client connection with its own read and write halves.
struct RawConn {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

impl RawConn {
    async fn connect(daemon: &TestDaemon) -> Self {
        let stream = UnixStream::connect(daemon.socket_path())
            .await
            .expect("raw socket should connect");
        let (read_half, write_half) = stream.into_split();
        Self {
            reader: BufReader::new(read_half),
            writer: write_half,
        }
    }

    /// Writes one complete framed request.
    async fn send(&mut self, request: &Request) {
        timeout(RESPONSE_TIMEOUT, write_frame(&mut self.writer, request))
            .await
            .expect("writing a frame should not block past the budget")
            .expect("writing a frame should succeed");
    }

    /// Writes pre-encoded frame bytes exactly as given, without adding a
    /// delimiter.
    async fn send_bytes(&mut self, bytes: &[u8]) {
        timeout(RESPONSE_TIMEOUT, async {
            self.writer.write_all(bytes).await?;
            self.writer.flush().await
        })
        .await
        .expect("writing bytes should not block past the budget")
        .expect("writing bytes should succeed");
    }

    /// Reads exactly one framed response.
    async fn recv(&mut self) -> Response {
        let frame = timeout(RESPONSE_TIMEOUT, read_frame(&mut self.reader))
            .await
            .expect("daemon should answer within the budget")
            .expect("reading a response should not fail")
            .expect("daemon should not close the connection before answering");
        serde_json::from_slice(&frame).expect("response should decode")
    }

    /// Negotiates the contract and returns the handshake response.
    async fn handshake(&mut self) -> Response {
        self.send(&Request::new(
            0,
            Method::ContractVersion,
            json!({ "client_protocol_major": 1 }),
        ))
        .await;
        let response = self.recv().await;
        assert_eq!(response.id, Some(0), "handshake id should be echoed");
        assert!(
            response.error.is_none(),
            "handshake should succeed: {response:?}"
        );
        response
    }
}

/// Encodes `requests` as one concatenated block of newline-delimited frames.
fn encode_frames(requests: &[Request]) -> Vec<u8> {
    let mut buffer = Vec::new();
    for request in requests {
        buffer.extend_from_slice(&serde_json::to_vec(request).expect("request should encode"));
        buffer.push(b'\n');
    }
    buffer
}

/// Builds the known-method requests for `ids`.
fn tool_requests(ids: std::ops::RangeInclusive<u64>) -> Vec<Request> {
    ids.map(|id| Request::new(id, Method::ToolsList, json!({})))
        .collect()
}

#[tokio::test]
async fn pipelined_requests_each_get_exactly_one_response() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");

    let mut conn = RawConn::connect(&daemon).await;
    conn.handshake().await;

    let ids: Vec<u64> = (100..=399).collect();
    let frames = encode_frames(&tool_requests(100..=399));
    conn.send_bytes(&frames).await;

    let mut received = Vec::with_capacity(ids.len());
    for _ in &ids {
        let response = conn.recv().await;
        assert!(
            response.result.is_some() && response.error.is_none(),
            "a negotiated known method answers with a result envelope: {response:?}"
        );
        received.push(
            response
                .id
                .expect("every dispatched request id is echoed exactly once"),
        );
    }

    let mut sorted = received.clone();
    sorted.sort_unstable();
    assert_eq!(sorted, ids, "the responses should cover every sent id");

    let mut unique = received;
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), 300, "no id may be answered twice");

    // The per-connection cap must not wedge the daemon for later clients.
    let client = daemon
        .connect()
        .await
        .expect("a fresh connection should still work");
    assert_eq!(client.version(), &ContractVersion::current());
    client.close().await.expect("client should close cleanly");
}

#[tokio::test]
async fn an_incomplete_frame_does_not_block_an_earlier_response() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");

    let mut conn = RawConn::connect(&daemon).await;
    conn.handshake().await;

    conn.send(&Request::new(2, Method::ToolsList, json!({})))
        .await;

    let third = Request::new(3, Method::SessionGet, json!({}));
    let encoded = serde_json::to_vec(&third).expect("request should encode");
    let split = encoded.len() / 2;
    conn.send_bytes(&encoded[..split]).await;

    let second = conn.recv().await;
    assert_eq!(
        second.id,
        Some(2),
        "the complete request should be answered while frame 3 is incomplete"
    );

    let mut rest = encoded[split..].to_vec();
    rest.push(b'\n');
    conn.send_bytes(&rest).await;

    let third_response = conn.recv().await;
    assert_eq!(third_response.id, Some(3), "frame 3 should be answered");
}

#[tokio::test]
async fn two_connections_keep_their_responses_separate() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");

    let mut first = RawConn::connect(&daemon).await;
    let mut second = RawConn::connect(&daemon).await;
    first.handshake().await;
    second.handshake().await;

    let first_ids: Vec<u64> = (1000..=1099).collect();
    let second_ids: Vec<u64> = (2000..=2099).collect();
    let first_frames = encode_frames(&tool_requests(1000..=1099));
    let second_frames = encode_frames(&tool_requests(2000..=2099));

    // Interleave the writes so both connections are in flight together.
    let first_chunks: Vec<&[u8]> = first_frames.chunks(512).collect();
    let second_chunks: Vec<&[u8]> = second_frames.chunks(512).collect();
    for index in 0..first_chunks.len().max(second_chunks.len()) {
        if let Some(fragment) = first_chunks.get(index) {
            first.send_bytes(fragment).await;
        }
        if let Some(fragment) = second_chunks.get(index) {
            second.send_bytes(fragment).await;
        }
    }

    let mut first_received = Vec::with_capacity(first_ids.len());
    for _ in &first_ids {
        first_received.push(
            first
                .recv()
                .await
                .id
                .expect("first connection should echo its own ids"),
        );
    }
    let mut second_received = Vec::with_capacity(second_ids.len());
    for _ in &second_ids {
        second_received.push(
            second
                .recv()
                .await
                .id
                .expect("second connection should echo its own ids"),
        );
    }

    first_received.sort_unstable();
    second_received.sort_unstable();
    assert_eq!(
        first_received, first_ids,
        "no cross-talk onto connection one"
    );
    assert_eq!(
        second_received, second_ids,
        "no cross-talk onto connection two"
    );
}

#[tokio::test]
async fn a_dropped_connection_does_not_disturb_another() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");

    {
        let mut abandoned = RawConn::connect(&daemon).await;
        abandoned.handshake().await;
        abandoned
            .send(&Request::new(7, Method::ToolsList, json!({})))
            .await;
        // Drop without reading the answer, mid-flight.
    }

    let mut survivor = RawConn::connect(&daemon).await;
    survivor.handshake().await;
    for id in 20..=24 {
        survivor
            .send(&Request::new(id, Method::ToolsList, json!({})))
            .await;
    }
    let mut received = Vec::new();
    for _ in 20..=24 {
        received.push(
            survivor
                .recv()
                .await
                .id
                .expect("surviving connection should be answered"),
        );
    }
    received.sort_unstable();
    assert_eq!(received, (20..=24).collect::<Vec<_>>());
}
