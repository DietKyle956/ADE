//! The multiplexed typed client over one Unix connection.
//!
//! A scripted peer accepts one connection, reads frames continuously, and can
//! answer out of order, after a delay, or by dropping the connection, so the
//! client's routing by request id, per-call deadlines, and close behaviour are
//! observable on real sockets.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tessik_protocol::{
    Client, ErrorCode, MAX_FRAME_SIZE, Method, Outcome, ProtocolError, Request, Response,
    read_frame, write_frame,
};
use tokio::io::BufReader;
use tokio::net::UnixListener;
use tokio::net::unix::OwnedReadHalf;
use tokio::sync::mpsc;

/// A single-connection Unix socket peer that runs a scripted server future.
struct Peer {
    dir: PathBuf,
    socket: PathBuf,
    task: tokio::task::JoinHandle<()>,
}

/// The peer's side of the connection: read requests, queue responses.
struct PeerConn {
    reader: BufReader<OwnedReadHalf>,
    out: mpsc::UnboundedSender<Response>,
}

impl PeerConn {
    /// Reads the next request frame, or `None` at EOF.
    async fn next(&mut self) -> Option<Request> {
        let frame = read_frame(&mut self.reader)
            .await
            .expect("peer read should not fail")?;
        Some(serde_json::from_slice(&frame).expect("request should decode"))
    }

    /// Queues a response; a dedicated writer task serializes the writes.
    fn send(&self, response: Response) {
        self.out
            .send(response)
            .expect("peer writer should be alive");
    }
}

impl Peer {
    fn spawn<F, Fut>(serve: F) -> Self
    where
        F: FnOnce(PeerConn) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "tessik-multiplex-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();

        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("peer should accept");
            let (read_half, mut write_half) = stream.into_split();
            let (out, mut responses) = mpsc::unbounded_channel::<Response>();
            let writer = tokio::spawn(async move {
                while let Some(response) = responses.recv().await {
                    if write_frame(&mut write_half, &response).await.is_err() {
                        break;
                    }
                }
            });
            serve(PeerConn {
                reader: BufReader::new(read_half),
                out,
            })
            .await;
            let _ = writer.await;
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

fn ok_response(id: u64, data: Value) -> Response {
    Response::success(id, json!({"status": "ok", "data": data}))
}

/// Answers the `contract.version` handshake the client sends on connect.
async fn handshake(conn: &mut PeerConn) {
    let request = conn.next().await.expect("handshake request");
    assert_eq!(request.method, "contract.version");
    conn.send(ok_response(request.id, daemon_version()));
}

#[tokio::test]
async fn concurrent_calls_are_matched_by_id_when_answered_in_reverse() {
    const CALLS: u64 = 32;
    let peer = Peer::spawn(|mut conn| async move {
        handshake(&mut conn).await;
        let mut requests = Vec::new();
        for _ in 0..CALLS {
            requests.push(conn.next().await.expect("request"));
        }
        for request in requests.into_iter().rev() {
            let n = request.params["n"].as_u64().expect("n param");
            conn.send(ok_response(request.id, json!({"echo": n})));
        }
    });

    let client = peer.connect().await.expect("handshake should succeed");
    let mut calls = Vec::new();
    for n in 0..CALLS {
        let client = client.clone();
        calls.push(tokio::spawn(async move {
            let outcome: Outcome<Value> = client
                .request(Method::Gc, json!({"n": n}))
                .await
                .expect("call should succeed");
            (n, outcome)
        }));
    }

    for call in calls {
        let (n, outcome) = call.await.expect("call task");
        assert_eq!(outcome, Outcome::ok(json!({"echo": n})));
    }

    client.close().await.expect("client should close");
    peer.finish().await;
}

#[tokio::test]
async fn a_domain_error_envelope_does_not_disturb_other_calls() {
    let peer = Peer::spawn(|mut conn| async move {
        handshake(&mut conn).await;
        let mut requests = Vec::new();
        for _ in 0..3 {
            requests.push(conn.next().await.expect("request"));
        }
        for request in requests {
            let n = request.params["n"].as_u64().expect("n param");
            if n == 1 {
                conn.send(Response::success(
                    request.id,
                    json!({
                        "status": "error",
                        "error": {"code": "not_implemented", "message": "nope"},
                    }),
                ));
            } else {
                conn.send(ok_response(request.id, json!({"echo": n})));
            }
        }
    });

    let client = peer.connect().await.expect("handshake should succeed");
    let first = client.clone();
    let second = client.clone();
    let third = client.clone();
    let (one, two, three) = tokio::join!(
        async move { first.request::<Value>(Method::Gc, json!({"n": 0})).await },
        async move { second.request::<Value>(Method::Gc, json!({"n": 1})).await },
        async move { third.request::<Value>(Method::Gc, json!({"n": 2})).await },
    );

    assert_eq!(one.expect("call 0"), Outcome::ok(json!({"echo": 0})));
    match two.expect("call 1") {
        Outcome::Error { error } => assert_eq!(error.code, "not_implemented"),
        other => panic!("expected the domain error envelope, got {other:?}"),
    }
    assert_eq!(three.expect("call 2"), Outcome::ok(json!({"echo": 2})));

    client.close().await.expect("client should close");
    peer.finish().await;
}

#[tokio::test]
async fn a_per_call_deadline_times_out_and_the_late_response_is_dropped() {
    let peer = Peer::spawn(|mut conn| async move {
        handshake(&mut conn).await;
        let slow = conn.next().await.expect("slow request");
        let fast = conn.next().await.expect("fast request");
        conn.send(ok_response(fast.id, json!({"echo": 2})));
        tokio::time::sleep(Duration::from_millis(500)).await;
        conn.send(ok_response(slow.id, json!({"echo": 1})));
        let after = conn.next().await.expect("request after the late response");
        conn.send(ok_response(after.id, json!({"echo": 3})));
    });

    let client = peer.connect().await.expect("handshake should succeed");

    let error = client
        .request_within::<Value>(Method::Gc, json!({"n": 1}), Duration::from_millis(50))
        .await
        .expect_err("the slow call should hit its deadline");
    assert_eq!(error.code, ErrorCode::Timeout);

    let second: Outcome<Value> = client
        .request(Method::Gc, json!({"n": 2}))
        .await
        .expect("the next call should succeed");
    assert_eq!(second, Outcome::ok(json!({"echo": 2})));

    // Let the peer deliver the late response; the client must drop it.
    tokio::time::sleep(Duration::from_millis(600)).await;

    let third: Outcome<Value> = client
        .request(Method::Gc, json!({"n": 3}))
        .await
        .expect("a late response must not disturb later calls");
    assert_eq!(third, Outcome::ok(json!({"echo": 3})));

    client.close().await.expect("client should close");
    peer.finish().await;
}

#[tokio::test]
async fn a_dropped_connection_fails_in_flight_calls_and_closes_the_client() {
    let seen = Arc::new(AtomicU64::new(0));
    let counter = seen.clone();
    let peer = Peer::spawn(move |mut conn| async move {
        handshake(&mut conn).await;
        for _ in 0..3 {
            conn.next().await.expect("in-flight request");
            counter.fetch_add(1, Ordering::SeqCst);
        }
        // Returning drops both halves, failing every call still in flight.
    });

    let client = peer.connect().await.expect("handshake should succeed");
    let mut calls = Vec::new();
    for n in 0..3 {
        let client = client.clone();
        calls.push(tokio::spawn(async move {
            client.request::<Value>(Method::Gc, json!({"n": n})).await
        }));
    }

    for call in calls {
        let error = call
            .await
            .expect("call task")
            .expect_err("in-flight call should fail");
        assert_eq!(error.code, ErrorCode::DaemonUnavailable);
    }
    assert!(client.is_closed(), "a dropped connection closes the client");
    assert_eq!(seen.load(Ordering::SeqCst), 3);

    let started = Instant::now();
    let later = client
        .request::<Value>(Method::Gc, json!({"n": 99}))
        .await
        .expect_err("a closed client rejects new calls");
    assert_eq!(later.code, ErrorCode::DaemonUnavailable);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "a closed client should fail without waiting on the socket"
    );
    assert_eq!(
        seen.load(Ordering::SeqCst),
        3,
        "a closed client must not write another frame"
    );

    client.close().await.expect("close should be idempotent");
    peer.finish().await;
}

#[tokio::test]
async fn clones_share_the_connection_and_complete_concurrently() {
    let peer = Peer::spawn(|mut conn| async move {
        handshake(&mut conn).await;
        let mut requests = Vec::new();
        for _ in 0..2 {
            requests.push(conn.next().await.expect("request"));
        }
        for request in requests {
            let n = request.params["n"].as_u64().expect("n param");
            conn.send(ok_response(request.id, json!({"echo": n})));
        }
    });

    let client = peer.connect().await.expect("handshake should succeed");
    let clone = client.clone();
    let (one, two) = tokio::join!(
        client.request::<Value>(Method::Gc, json!({"n": 5})),
        clone.request::<Value>(Method::Gc, json!({"n": 6})),
    );

    assert_eq!(one.expect("first call"), Outcome::ok(json!({"echo": 5})));
    assert_eq!(two.expect("second call"), Outcome::ok(json!({"echo": 6})));

    client.close().await.expect("client should close");
    peer.finish().await;
}

#[tokio::test]
async fn an_oversized_outbound_frame_is_rejected_locally() {
    let seen = Arc::new(AtomicU64::new(0));
    let counter = seen.clone();
    let peer = Peer::spawn(move |mut conn| async move {
        handshake(&mut conn).await;
        let request = conn.next().await.expect("only a valid frame should arrive");
        counter.fetch_add(1, Ordering::SeqCst);
        assert_eq!(request.method, "gc");
        assert_eq!(request.params, json!({}));
        conn.send(ok_response(request.id, json!({"echo": "small"})));
    });

    let client = peer.connect().await.expect("handshake should succeed");

    let error = client
        .request::<Value>(Method::Gc, json!({"padding": "a".repeat(MAX_FRAME_SIZE)}))
        .await
        .expect_err("an oversized frame should be rejected");
    assert_eq!(error.code, ErrorCode::FrameTooLarge);

    let outcome: Outcome<Value> = client
        .request(Method::Gc, json!({}))
        .await
        .expect("the same client should still serve a normal call");
    assert_eq!(outcome, Outcome::ok(json!({"echo": "small"})));
    assert_eq!(
        seen.load(Ordering::SeqCst),
        1,
        "the peer must never see the oversized frame"
    );

    client.close().await.expect("client should close");
    peer.finish().await;
}
