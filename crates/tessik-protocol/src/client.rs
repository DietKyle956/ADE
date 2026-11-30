//! Single-connection request client over a Unix socket.

use std::path::Path;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use crate::contract::ContractVersion;
use crate::error::{ErrorCode, ProtocolError};
use crate::frame::{FrameError, read_frame, write_frame};
use crate::method::Method;
use crate::wire::{Request, Response};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// An async request/response client allowing exactly one in-flight request per
/// connection.
#[derive(Debug)]
pub struct Client {
    stream: BufReader<UnixStream>,
    next_id: u64,
    timeout: Duration,
}

impl Client {
    /// Connects to the daemon listening on `path`.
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
        Ok(Self {
            stream: BufReader::new(stream),
            next_id: 1,
            timeout: DEFAULT_TIMEOUT,
        })
    }

    /// Overrides how long each write and read may take.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Sends one request and decodes its result.
    pub async fn request<T>(&mut self, method: Method, params: Value) -> Result<T, ProtocolError>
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

    /// Fetches the daemon's contract version.
    pub async fn contract_version(&mut self) -> Result<ContractVersion, ProtocolError> {
        self.request(Method::ContractVersion, json!({})).await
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
