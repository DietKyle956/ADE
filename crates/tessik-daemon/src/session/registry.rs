//! In-memory Session registry and per-Session lifecycle state.
//!
//! The registry maps every Session the daemon knows about to its [`Entry`].
//! Entries stay after `end` so a repeated `end` answers the same result; a
//! failed provision removes its entry again. The registry lock is synchronous
//! and never held across an `.await`; each entry instead owns an asynchronous
//! lock that serializes provisioning against teardown.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use tessik_protocol::{ServiceStatus, SessionId};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

/// Session-scoped runtime resources a Session created, recorded as each one
/// appears.
///
/// Teardown walks this record so it only ever removes resources belonging to
/// one Session, in the reverse of the order they were created. Cache volumes
/// are workspace-scoped and outlive Sessions by design, so they are never
/// recorded here.
#[derive(Debug, Default)]
pub(crate) struct Resources {
    /// The Session's private network, once created.
    pub(crate) network: Option<String>,
    /// Service containers, in creation order.
    pub(crate) containers: Vec<String>,
}

/// Where a Session is in its lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    /// Registered but not yet fully provisioned.
    Provisioning,
    /// Provisioned and either ready or degraded; live until ended.
    Live,
    /// Torn down after a successful `end`.
    Ended,
    /// Provisioning failed; the registry entry is dropped.
    Failed,
}

/// Mutable state guarded by a Session's asynchronous lifecycle lock.
#[derive(Debug)]
pub(crate) struct EntryState {
    /// Current lifecycle phase.
    pub(crate) phase: Phase,
    /// Resources created so far.
    pub(crate) resources: Resources,
    /// Service statuses captured at the end of provisioning.
    pub(crate) services: Vec<ServiceStatus>,
}

/// One registered Session.
#[derive(Debug)]
pub(crate) struct Entry {
    /// Absolute Workspace path reported on every result.
    pub(crate) workspace: String,
    /// Optional Session label reported on every result.
    pub(crate) name: Option<String>,
    state: Arc<AsyncMutex<EntryState>>,
    ended: AtomicBool,
}

impl Entry {
    /// Registers a new Session in the provisioning phase.
    pub(crate) fn new(workspace: String, name: Option<String>) -> Self {
        Self {
            workspace,
            name,
            state: Arc::new(AsyncMutex::new(EntryState {
                phase: Phase::Provisioning,
                resources: Resources::default(),
                services: Vec::new(),
            })),
            ended: AtomicBool::new(false),
        }
    }

    /// Locks this Session's lifecycle state.
    ///
    /// `create` holds this guard for the whole provisioning run, so a
    /// concurrent `end` waits for a consistent Environment before tearing it
    /// down.
    pub(crate) async fn lock(&self) -> OwnedMutexGuard<EntryState> {
        Arc::clone(&self.state).lock_owned().await
    }

    /// Marks the Session ended for the synchronous [`Registry::exists`] check.
    pub(crate) fn mark_ended(&self) {
        self.ended.store(true, Ordering::SeqCst);
    }

    /// Reports whether the Session has ended.
    pub(crate) fn is_ended(&self) -> bool {
        self.ended.load(Ordering::SeqCst)
    }
}

/// The in-memory map of live and ended Sessions.
#[derive(Debug, Default)]
pub(crate) struct Registry {
    entries: Mutex<HashMap<SessionId, Arc<Entry>>>,
}

impl Registry {
    /// Creates an empty registry.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Publishes an entry for `id`.
    pub(crate) fn insert(&self, id: SessionId, entry: Arc<Entry>) {
        self.entries().insert(id, entry);
    }

    /// Returns the entry registered for `id`.
    pub(crate) fn get(&self, id: &SessionId) -> Option<Arc<Entry>> {
        self.entries().get(id).cloned()
    }

    /// Removes `id`, used when provisioning fails.
    pub(crate) fn remove(&self, id: &SessionId) {
        self.entries().remove(id);
    }

    /// Reports whether `id` names a Session that has not ended.
    pub(crate) fn exists(&self, id: &SessionId) -> bool {
        self.entries()
            .get(id)
            .is_some_and(|entry| !entry.is_ended())
    }

    /// Locks the registry map, recovering from a poisoned lock.
    fn entries(&self) -> MutexGuard<'_, HashMap<SessionId, Arc<Entry>>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}
