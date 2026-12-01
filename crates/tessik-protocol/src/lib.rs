//! The Tessik contract: wire types, methods, tools, framing, and an async
//! request client. Every surface depends on this crate.

pub mod client;
pub mod clock;
pub mod contract;
pub mod error;
pub mod exec;
pub mod frame;
pub mod logging;
pub mod method;
pub mod outcome;
pub mod paths;
pub mod service_restart;
pub mod session;
pub mod spawn;
pub mod tools;
pub mod wire;

pub use client::Client;
pub use clock::{Clock, SystemClock};
pub use contract::{ContractVersion, ContractVersionParams};
pub use error::{ErrorCode, ProtocolError};
pub use exec::{DEFAULT_EXEC_TIMEOUT_MS, EXEC_TAIL_LIMIT, ExecArgumentError, ExecData, ExecParams};
pub use frame::{FrameError, MAX_FRAME_SIZE, read_frame, write_frame};
pub use logging::{LOG_FILTER_ENV, init_logging};
pub use method::Method;
pub use outcome::{
    EXEC_FAILED, INVALID_ARGUMENTS, INVALID_CONFIG, NOT_IMPLEMENTED, Outcome, PROVISION_FAILED,
    RUNTIME_UNAVAILABLE, SERVICE_NOT_FOUND, SETUP_FAILED, ToolError, UNKNOWN_SESSION, UNKNOWN_TOOL,
};
pub use paths::{
    DataPath, PathError, PathInputs, ResolvedPaths, SocketPath, resolve, resolve_data_dir,
    resolve_socket,
};
pub use service_restart::{ServiceRestartArgumentError, ServiceRestartParams};
pub use session::{
    LOG_TAIL_LIMIT, ServiceRole, ServiceState, ServiceStatus, SessionCreateParams, SessionData,
    SessionEndParams, SessionId, SessionState,
};
pub use spawn::{DAEMON_BIN_ENV, DEFAULT_SPAWN_DEADLINE, SpawnOptions, connect_or_spawn};
pub use tools::{TOOL_COUNT, ToolCallParams, ToolDefinition, find as find_tool, tools};
pub use wire::{ErrorObject, JSONRPC_VERSION, Request, Response};

/// Semver of this contract crate.
pub const CONTRACT_SEMVER: &str = env!("CARGO_PKG_VERSION");
/// Protocol major version served by the daemon.
pub const PROTOCOL_MAJOR: u32 = 1;
/// Oldest client major version the daemon accepts.
pub const MIN_CLIENT_MAJOR: u32 = 1;
/// Process exit status a daemon uses when another daemon owns the instance lock.
pub const EXIT_ALREADY_RUNNING: i32 = 75;
