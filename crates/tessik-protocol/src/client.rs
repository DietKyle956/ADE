//! Multiplexed request client over one Unix socket connection.
//!
//! One [`Client`] owns one connection and splits it into a background reader
//! task and a serialized writer task. Every clone shares the same connection,
//! request id counter, pending map, and tasks, so concurrent calls from any
//! clone interleave on the wire and each response is routed back by id.
//!
//! [`Client::connect`] negotiates the contract version once, as the first call
//! on the connection, and caches it. A connection that has not been negotiated
//! is never returned.

use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::trace;

use crate::PROTOCOL_MAJOR;
use crate::contract::{ContractVersion, ContractVersionParams};
use crate::error::{ErrorCode, ProtocolError};
use crate::frame::{MAX_FRAME_SIZE, read_frame};
use crate::method::Method;
use crate::outcome::{Outcome, ToolError};
use crate::wire::{Request, Response};

/// Default deadline for a request, covering enqueue plus the response wait.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Most requests the writer task may hold in its queue at once.
const IN_FLIGHT_CAP: usize = 128;

/// State shared by every clone of a [`Client`].
struct Shared {
    /// Monotonic request id source; starts at 1.
    next_id: AtomicU64,
    /// Callers waiting for a response, keyed by request id.
    pending: Mutex<HashMap<u64, oneshot::Sender<Response>>>,
    /// Set once the connection is gone; every later call fails fast.
    closed: AtomicBool,
    /// Frames queued for the writer task; serializing here is the only write
    /// path, so concurrent callers never interleave bytes.
    writer: mpsc::Sender<Vec<u8>>,
    /// The negotiated contract version, filled in by `connect`.
    version: OnceLock<ContractVersion>,
    reader_task: Mutex<Option<JoinHandle<()>>>,
    writer_task: Mutex<Option<JoinHandle<()>>>,
}

impl Shared {
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn pending(&self) -> MutexGuard<'_, HashMap<u64, oneshot::Sender<Response>>> {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Marks the client closed and wakes every waiting call.
    ///
    /// The closing store happens before the pending map is drained, so a call
    /// racing with the close either sees the flag while registering or has its
    /// responder dropped by the drain.
    fn fail_all(&self) {
        self.closed.store(true, Ordering::Release);
        self.pending().clear();
    }

    /// Routes a decoded response to the call waiting on its id.
    fn deliver(&self, response: Response) {
        match response.id {
            Some(id) => match self.pending().remove(&id) {
                Some(waiter) => {
                    let _ = waiter.send(response);
                }
                None => trace!(request_id = id, "dropping response with no pending call"),
            },
            None => trace!("dropping response without an id"),
        }
    }

    fn take_reader(&self) -> Option<JoinHandle<()>> {
        self.reader_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    fn take_writer(&self) -> Option<JoinHandle<()>> {
        self.writer_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    /// Aborts both background tasks, dropping the socket halves.
    fn abort_tasks(&self) {
        if let Some(task) = self.take_reader() {
            task.abort();
        }
        if let Some(task) = self.take_writer() {
            task.abort();
        }
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        // The tasks hold `Weak` references, so this is the only owner left;
        // aborting them guarantees a dropped client never leaks either task.
        self.abort_tasks();
    }
}

/// A multiplexed async request client over one Unix socket.
///
/// Clones share the connection and all background state. Every call takes
/// `&self`, so a value can be shared behind [`Arc`] or cloned freely.
#[derive(Clone)]
pub struct Client {
    shared: Arc<Shared>,
    timeout: Duration,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("version", self.version())
            .field("closed", &self.is_closed())
            .finish()
    }
}

impl Client {
    /// Connects to the daemon listening on `path` and completes the handshake.
    ///
    /// The client sends `contract.version` with its compiled protocol major
    /// before returning, so a successful `connect` means the daemon accepted
    /// this client. A refused handshake is a [`ProtocolError`] with
    /// [`ErrorCode::VersionMismatch`]; an unnegotiated connection is never
    /// returned.
    pub async fn connect(path: impl AsRef<Path>) -> Result<Self, ProtocolError> {
        let stream = UnixStream::connect(path.as_ref()).await.map_err(|error| {
            ProtocolError::new(
                ErrorCode::DaemonUnavailable,
                format!(
                    "failed to connect to daemon at {}: {error}",
                    path.as_ref().display()
                ),
            )
        })?;

        let (read_half, write_half) = stream.into_split();
        let (writer, frames) = mpsc::channel(IN_FLIGHT_CAP);
        let shared = Arc::new(Shared {
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
            writer,
            version: OnceLock::new(),
            reader_task: Mutex::new(None),
            writer_task: Mutex::new(None),
        });

        let reader = tokio::spawn(reader_task(
            BufReader::new(read_half),
            Arc::downgrade(&shared),
        ));
        let writer = tokio::spawn(writer_task(write_half, frames, Arc::downgrade(&shared)));
        *shared
            .reader_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(reader);
        *shared
            .writer_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(writer);

        let client = Self {
            shared,
            timeout: DEFAULT_TIMEOUT,
        };

        let version = client.contract_version().await?;
        if !version.accepts_client_major(PROTOCOL_MAJOR) {
            return Err(version_mismatch(&version));
        }
        let _ = client.shared.version.set(version);
        Ok(client)
    }

    /// Overrides this client's default request deadline.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The contract version negotiated when this client connected.
    pub fn version(&self) -> &ContractVersion {
        self.shared.version.get_or_init(ContractVersion::current)
    }

    /// Whether the connection is gone; every later call then fails fast.
    pub fn is_closed(&self) -> bool {
        self.shared.is_closed()
    }

    /// Sends one request and decodes its result envelope within the client's
    /// default deadline.
    ///
    /// A domain outcome arrives as [`Outcome`] even when it reports an error;
    /// a JSON-RPC error is a [`ProtocolError`] instead.
    pub async fn request<T>(
        &self,
        method: Method,
        params: Value,
    ) -> Result<Outcome<T>, ProtocolError>
    where
        T: DeserializeOwned,
    {
        self.send(method, params, self.timeout).await
    }

    /// Sends one request and decodes its result envelope within `timeout`.
    ///
    /// The deadline covers enqueueing the frame plus waiting for the response.
    pub async fn request_within<T>(
        &self,
        method: Method,
        params: Value,
        timeout: Duration,
    ) -> Result<Outcome<T>, ProtocolError>
    where
        T: DeserializeOwned,
    {
        self.send(method, params, timeout).await
    }

    async fn send<T>(
        &self,
        method: Method,
        params: Value,
        timeout: Duration,
    ) -> Result<Outcome<T>, ProtocolError>
    where
        T: DeserializeOwned,
    {
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let request = Request::new(id, method, params);
        let mut frame = serde_json::to_vec(&request).map_err(|error| {
            ProtocolError::new(
                ErrorCode::Internal,
                format!("failed to encode request: {error}"),
            )
        })?;
        frame.push(b'\n');
        if frame.len() > MAX_FRAME_SIZE {
            return Err(ProtocolError::new(
                ErrorCode::FrameTooLarge,
                "request frame exceeds the 1 MiB limit",
            ));
        }
        if self.shared.is_closed() {
            return Err(connection_closed());
        }

        let deadline = tokio::time::Instant::now() + timeout;
        let (waiter, response) = oneshot::channel();
        {
            let mut pending = self.shared.pending();
            // Re-check under the map lock so a close that flipped the flag and
            // drained concurrently cannot leave this call waiting forever.
            if self.shared.is_closed() {
                return Err(connection_closed());
            }
            pending.insert(id, waiter);
        }

        match tokio::time::timeout_at(deadline, self.shared.writer.send(frame)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                self.shared.pending().remove(&id);
                return Err(connection_closed());
            }
            Err(_) => {
                self.shared.pending().remove(&id);
                return Err(deadline_expired());
            }
        }

        match tokio::time::timeout_at(deadline, response).await {
            Ok(Ok(response)) => self.decode(id, response),
            Ok(Err(_)) => Err(connection_closed()),
            Err(_) => {
                self.shared.pending().remove(&id);
                Err(deadline_expired())
            }
        }
    }

    fn decode<T>(&self, id: u64, response: Response) -> Result<Outcome<T>, ProtocolError>
    where
        T: DeserializeOwned,
    {
        if let Some(error) = response.error {
            // A null id is the one response that cannot be routed by id, so an
            // error carrying it belongs to whichever call received it. A
            // mismatched non-null id never silently resolves another caller.
            if response.id.is_some() && response.id != Some(id) {
                return Err(id_mismatch(id, response.id));
            }
            let code = error
                .data
                .get("code")
                .and_then(Value::as_str)
                .and_then(|name| name.parse::<ErrorCode>().ok())
                .or_else(|| ErrorCode::from_wire_code(error.code))
                .unwrap_or(ErrorCode::Internal);
            return Err(ProtocolError {
                code,
                message: error.message,
                data: Some(error.data),
            });
        }

        if response.id != Some(id) {
            return Err(id_mismatch(id, response.id));
        }

        let result = response.result.unwrap_or(Value::Null);
        serde_json::from_value(result).map_err(|error| {
            ProtocolError::new(
                ErrorCode::Internal,
                format!("unexpected result shape: {error}"),
            )
        })
    }

    /// Repeats the handshake and returns the daemon's contract version.
    ///
    /// `contract.version` stays valid on a negotiated connection, so this
    /// doubles as a liveness probe. An unexpected error envelope here means the
    /// connection cannot be negotiated, so it surfaces as a [`ProtocolError`]
    /// rather than an [`Outcome`].
    pub async fn contract_version(&self) -> Result<ContractVersion, ProtocolError> {
        let params = handshake_params()?;
        let outcome = self.request(Method::ContractVersion, params).await?;
        outcome.into_data().map_err(tool_error)
    }

    /// Marks the client closed, fails pending calls, and stops the tasks.
    ///
    /// Teardown is initiated before this returns; other clones observe the
    /// closed state. Calling it again on another clone is harmless.
    pub async fn close(self) -> Result<(), ProtocolError> {
        self.shared.fail_all();
        self.shared.abort_tasks();
        Ok(())
    }
}

/// Reads responses forever and routes each one to its waiting call.
///
/// A clean EOF, a read failure, an oversized inbound frame, or a response that
/// does not decode closes the client and fails every pending call.
async fn reader_task(mut reader: BufReader<OwnedReadHalf>, shared: Weak<Shared>) {
    loop {
        let frame = read_frame(&mut reader).await;
        let Some(shared) = shared.upgrade() else {
            return;
        };
        match frame {
            Ok(Some(bytes)) => match serde_json::from_slice::<Response>(&bytes) {
                Ok(response) => shared.deliver(response),
                Err(error) => {
                    trace!(%error, "undecodable response; closing client");
                    shared.fail_all();
                    return;
                }
            },
            Ok(None) => {
                shared.fail_all();
                return;
            }
            Err(error) => {
                trace!(%error, "read failed; closing client");
                shared.fail_all();
                return;
            }
        }
    }
}

/// Writes queued frames in order until every sender is gone or a write fails.
async fn writer_task(
    mut writer: OwnedWriteHalf,
    mut frames: mpsc::Receiver<Vec<u8>>,
    shared: Weak<Shared>,
) {
    while let Some(frame) = frames.recv().await {
        if writer.write_all(&frame).await.is_err() || writer.flush().await.is_err() {
            if let Some(shared) = shared.upgrade() {
                shared.fail_all();
            }
            return;
        }
    }
    let _ = writer.shutdown().await;
}

/// The `contract.version` params naming the protocol major this build speaks.
fn handshake_params() -> Result<Value, ProtocolError> {
    serde_json::to_value(ContractVersionParams::new(PROTOCOL_MAJOR)).map_err(|error| {
        ProtocolError::new(
            ErrorCode::Internal,
            format!("failed to encode contract.version params: {error}"),
        )
    })
}

/// Lifts an error envelope into a protocol error for a call that cannot fail
/// with a domain outcome, such as the handshake itself.
///
/// An error envelope there means the connection was never negotiated, so the
/// failure belongs on the protocol channel as a version mismatch.
fn tool_error(error: ToolError) -> ProtocolError {
    ProtocolError {
        code: ErrorCode::VersionMismatch,
        message: format!("{}: {}", error.code, error.message),
        data: error.data,
    }
}

/// Refuses a version whose accepted range excludes this client's major.
fn version_mismatch(version: &ContractVersion) -> ProtocolError {
    ProtocolError {
        code: ErrorCode::VersionMismatch,
        message: format!(
            "daemon contract {} accepts protocol majors {}..={}, not client major {}",
            version.semver, version.min_client_major, version.protocol_major, PROTOCOL_MAJOR
        ),
        data: Some(version.mismatch_data()),
    }
}

fn connection_closed() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::DaemonUnavailable,
        "the daemon connection is closed",
    )
}

fn deadline_expired() -> ProtocolError {
    ProtocolError::new(ErrorCode::Timeout, "the request deadline expired")
}

fn id_mismatch(expected: u64, actual: Option<u64>) -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Internal,
        format!("response id mismatch: expected {expected}, got {actual:?}"),
    )
}
