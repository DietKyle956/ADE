//! Black-box tests for concurrent, multiplexed dispatch on one connection.
//!
//! Each test spawns the real `tessikd` binary and speaks raw newline-delimited
//! frames on real Unix sockets, so pipelining, ordering, and connection
//! isolation are observed exactly as a client would see them. Nothing here
//! reaches into daemon internals.

use std::time::Duration;

use serde_json::{Value, json};
use tessik_protocol::{
    ContractVersion, Method, NOT_IMPLEMENTED, Outcome, Request, Response, read_frame, write_frame,
};
use tessik_testkit::TestDaemon;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::task::JoinSet;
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

/// Reads one response for every id in `ids`, returning them in `ids` order.
async fn recv_ids(conn: &mut RawConn, ids: &[u64]) -> Vec<Response> {
    let mut found: Vec<Option<Response>> = ids.iter().map(|_| None).collect();
    for _ in ids {
        let response = conn.recv().await;
        let id = response.id.expect("every response echoes an id");
        let slot = ids
            .iter()
            .position(|expected| *expected == id)
            .unwrap_or_else(|| panic!("unexpected response id {id}"));
        assert!(found[slot].is_none(), "id {id} was answered twice");
        found[slot] = Some(response);
    }
    found
        .into_iter()
        .map(|response| response.expect("every id is answered"))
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
    client.close().await;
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

#[tokio::test]
async fn pipelined_handshake_order_is_deterministic() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");

    // A frame read before the handshake keeps the state it was read in, even
    // though its response may be written after the handshake's.
    let mut before = RawConn::connect(&daemon).await;
    before
        .send_bytes(&encode_frames(&[
            Request::new(2, Method::SessionGet, json!({})),
            Request::new(
                3,
                Method::ContractVersion,
                json!({ "client_protocol_major": 1 }),
            ),
        ]))
        .await;

    let responses: Vec<Response> = recv_ids(&mut before, &[2, 3]).await;
    let [session_get, handshake]: [Response; 2] =
        responses.try_into().expect("two responses should arrive");

    assert!(
        session_get.result.is_none(),
        "a protocol error carries no result: {session_get:?}"
    );
    let error = session_get
        .error
        .expect("session.get before the handshake is a protocol error");
    assert_eq!(
        error.code, -32002,
        "the refusal uses the version_mismatch wire code"
    );
    assert_eq!(
        error.data.get("code").and_then(Value::as_str),
        Some("version_mismatch"),
    );

    assert!(
        handshake.error.is_none(),
        "the handshake frame itself should succeed: {handshake:?}"
    );
    let envelope = handshake.result.expect("the handshake returns a result");
    assert_eq!(
        envelope.get("status").and_then(Value::as_str),
        Some("ok"),
        "the handshake result is an ok envelope",
    );

    // The mirrored order: the handshake is read first, so the later frame sees
    // a negotiated connection and reaches method handling.
    let mut after = RawConn::connect(&daemon).await;
    after
        .send_bytes(&encode_frames(&[
            Request::new(
                1,
                Method::ContractVersion,
                json!({ "client_protocol_major": 1 }),
            ),
            Request::new(2, Method::SessionGet, json!({})),
        ]))
        .await;

    let responses: Vec<Response> = recv_ids(&mut after, &[1, 2]).await;
    let [handshake, session_get]: [Response; 2] =
        responses.try_into().expect("two responses should arrive");

    assert!(
        handshake.error.is_none(),
        "the handshake frame should succeed: {handshake:?}"
    );
    let envelope = handshake.result.expect("the handshake returns a result");
    assert_eq!(
        envelope.get("status").and_then(Value::as_str),
        Some("ok"),
        "the handshake result is an ok envelope",
    );

    assert!(
        session_get.error.is_none(),
        "a negotiated known method answers with a result envelope: {session_get:?}"
    );
    let envelope = session_get
        .result
        .expect("a negotiated known method returns a result");
    assert_eq!(
        envelope.get("status").and_then(Value::as_str),
        Some("error"),
        "an unimplemented method reports a domain error envelope",
    );
    assert_eq!(
        envelope
            .get("error")
            .and_then(|error| error.get("code"))
            .and_then(Value::as_str),
        Some(NOT_IMPLEMENTED),
    );
}

#[tokio::test]
async fn two_typed_clients_interleave_calls_on_one_daemon() {
    let daemon = TestDaemon::spawn()
        .await
        .expect("daemon should become ready");

    let first = daemon.connect().await.expect("first client should connect");
    let second = daemon
        .connect()
        .await
        .expect("second client should connect");

    let mut calls = JoinSet::new();
    for (label, client) in [("first", first.clone()), ("second", second.clone())] {
        for index in 0..16u64 {
            let client = client.clone();
            calls.spawn(async move {
                let params = json!({ "session_id": format!("{label}-{index}") });
                let outcome: Outcome<Value> = client
                    .request(Method::Gc, params)
                    .await
                    .expect("a known method answers with a domain outcome");
                (label, index, outcome)
            });
        }
    }

    let mut answered = 0;
    while let Some(joined) = calls.join_next().await {
        let (label, index, outcome) = joined.expect("call task should not panic");
        match outcome {
            Outcome::Error { error } => assert_eq!(
                error.code, NOT_IMPLEMENTED,
                "{label} call {index} should report an unimplemented method"
            ),
            other => panic!("{label} call {index} should be a domain error: {other:?}"),
        }
        answered += 1;
    }
    assert_eq!(answered, 32, "both clients should get every call answered");

    for (label, client) in [("first", &first), ("second", &second)] {
        assert!(!client.is_closed(), "{label} client should stay open");
    }
    assert_eq!(
        first.version(),
        second.version(),
        "both clients should negotiate the same contract version",
    );
    assert_eq!(first.version(), &ContractVersion::current());

    first.close().await;
    second.close().await;
}
