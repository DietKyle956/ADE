//! Single-connection request client over a Unix socket.
//!
//! [`Client::connect`] negotiates the contract version once, as the first call
//! on the connection, and caches it. Every later request decodes exactly one
//! result [`Outcome`] envelope.

use std::path::Path;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use crate::PROTOCOL_MAJOR;
use crate::contract::{ContractVersion, ContractVersionParams};
use crate::error::{ErrorCode, ProtocolError};
use crate::frame::{FrameError, read_frame, write_frame};
use crate::method::Method;
use crate::outcome::{Outcome, ToolError};
use crate::wire::{Request, Response};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// An async request/response client allowing exactly one in-flight request per
/// connection.
#[derive(Debug)]
pub struct Client {
    stream: BufReader<UnixStream>,
    next_id: u64,
    timeout: Duration,
    version: ContractVersion,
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
        // The placeholder is overwritten by the negotiated version before the
        // client is handed out; a failed handshake drops the client.
        let mut client = Self {
            stream: BufReader::new(stream),
            next_id: 1,
            timeout: DEFAULT_TIMEOUT,
            version: ContractVersion::current(),
        };
        let version = client.contract_version().await?;
        if !version.accepts_client_major(PROTOCOL_MAJOR) {
            return Err(version_mismatch(&version));
        }
        client.version = version;
        Ok(client)
    }

    /// Overrides how long each write and read may take.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The contract version negotiated when this client connected.
    pub fn version(&self) -> &ContractVersion {
        &self.version
    }

    /// Sends one request and decodes its result envelope.
    ///
    /// A domain outcome arrives as [`Outcome`] even when it reports an error;
    /// a JSON-RPC error is a [`ProtocolError`] instead.
    pub async fn request<T>(
        &mut self,
        method: Method,
        params: Value,
    ) -> Result<Outcome<T>, ProtocolError>
    where
        T: DeserializeOwned,
    {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let request = Request::new(id, method, params);

        match tokio::time::timeout(self.timeout, write_frame(&mut self.stream, &request)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(frame_error(error)),
            Err(_) => {
                return Err(ProtocolError::new(
                    ErrorCode::Timeout,
                    "timed out writing request",
                ));
            }
        }

        let bytes = match tokio::time::timeout(self.timeout, read_frame(&mut self.stream)).await {
            Ok(Ok(Some(bytes))) => bytes,
            Ok(Ok(None)) => {
                return Err(ProtocolError::new(
                    ErrorCode::DaemonUnavailable,
                    "daemon closed the connection before responding",
                ));
            }
            Ok(Err(error)) => return Err(frame_error(error)),
            Err(_) => {
                return Err(ProtocolError::new(
                    ErrorCode::Timeout,
                    "timed out waiting for response",
                ));
            }
        };

        let response: Response = serde_json::from_slice(&bytes).map_err(|error| {
            ProtocolError::new(ErrorCode::Internal, format!("malformed response: {error}"))
        })?;

        if let Some(error) = response.error {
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
    pub async fn contract_version(&mut self) -> Result<ContractVersion, ProtocolError> {
        let params = handshake_params()?;
        let outcome = self.request(Method::ContractVersion, params).await?;
        outcome.into_data().map_err(tool_error)
    }

    /// Shuts down the write half of the connection.
    pub async fn close(mut self) -> Result<(), ProtocolError> {
        self.stream.get_mut().shutdown().await.map_err(|error| {
            ProtocolError::new(
                ErrorCode::Io,
                format!("failed to close connection: {error}"),
            )
        })
    }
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

fn frame_error(error: FrameError) -> ProtocolError {
    match error {
        FrameError::TooLarge { .. } => {
            ProtocolError::new(ErrorCode::FrameTooLarge, "frame exceeds the 1 MiB limit")
        }
        FrameError::Io(source) => {
            ProtocolError::new(ErrorCode::Io, format!("frame I/O failed: {source}"))
        }
        FrameError::Json(source) => {
            ProtocolError::new(ErrorCode::Internal, format!("frame JSON failed: {source}"))
        }
    }
}

fn id_mismatch(expected: u64, actual: Option<u64>) -> ProtocolError {
    ProtocolError::new(
        ErrorCode::Internal,
        format!("response id mismatch: expected {expected}, got {actual:?}"),
    )
}
