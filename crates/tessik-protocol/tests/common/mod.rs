//! Shared socket fixtures for the protocol integration tests.
//!
//! Each integration test binary compiles this module separately, so not every
//! helper is used by every binary.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use tokio::net::UnixListener;

/// A unique temp directory holding one bound Unix socket.
///
/// The fixture owns the directory and removes it on drop or through `finish`.
pub struct SocketFixture {
    dir: PathBuf,
    socket: PathBuf,
    listener: Option<UnixListener>,
}

impl SocketFixture {
    /// Creates a unique directory and binds `daemon.sock` inside it.
    pub fn bind(prefix: &str) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture dir should be creatable");
        let socket = dir.join("daemon.sock");
        let listener = UnixListener::bind(&socket).expect("fixture socket should bind");

        Self {
            dir,
            socket,
            listener: Some(listener),
        }
    }

    /// The path to the bound socket.
    pub fn socket_path(&self) -> &Path {
        &self.socket
    }

    /// Moves the listener into the caller's accept loop.
    pub fn take_listener(&mut self) -> UnixListener {
        self.listener
            .take()
            .expect("fixture listener is taken once")
    }

    /// Removes the temp directory now; dropping does the same.
    pub fn finish(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Drop for SocketFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The version envelope every scripted peer reports.
pub fn daemon_version() -> Value {
    json!({
        "semver": "0.1.0",
        "protocol_major": 1,
        "min_client_major": 1,
        "capabilities": [],
    })
}
