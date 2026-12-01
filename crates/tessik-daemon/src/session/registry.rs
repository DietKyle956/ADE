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

use tessik_protocol::{ServiceStatus, SessionId, SessionState};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio::task::JoinHandle;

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
    /// Service statuses, kept current by the background supervisors.
    pub(crate) services: Vec<ServiceStatus>,
    /// Session-wide state as last published by provisioning or supervision.
    ///
    /// F3 exposes no read method (`session.get` is F4), so this stays in the
    /// registry rather than on the wire after create: it keeps the live state
    /// accurate for F4's read path, while F3 surfaces a supervision failure as
    /// a `failed` Service in `session.end`.
    pub(crate) session_state: SessionState,
}

/// Where `exec` runs inside one Session.
#[derive(Debug, Clone)]
pub(crate) struct ExecTarget {
    /// Container name of the app Service.
    pub(crate) container: String,
    /// Working directory `exec` uses when the call does not name one.
    pub(crate) working_dir: String,
}

/// One registered Session.
#[derive(Debug)]
pub(crate) struct Entry {
    /// Absolute Workspace path reported on every result.
    pub(crate) workspace: String,
    /// Optional Session label reported on every result.
    pub(crate) name: Option<String>,
    /// Target of `exec` for this Session.
    exec_target: ExecTarget,
    state: Arc<AsyncMutex<EntryState>>,
    ended: AtomicBool,
    /// Background health supervision tasks, one per Service.
    supervisors: Mutex<Vec<JoinHandle<()>>>,
}

impl Entry {
    /// Registers a new Session in the provisioning phase.
    pub(crate) fn new(workspace: String, name: Option<String>, exec_target: ExecTarget) -> Self {
        Self {
            workspace,
            name,
            exec_target,
            state: Arc::new(AsyncMutex::new(EntryState {
                phase: Phase::Provisioning,
                resources: Resources::default(),
                services: Vec::new(),
                // A Session that has not published a live state is never
                // reported as ready; the first result replaces this value.
                session_state: SessionState::Degraded,
            })),
            ended: AtomicBool::new(false),
            supervisors: Mutex::new(Vec::new()),
        }
    }

    /// Returns the container and default working directory for `exec`.
    pub(crate) fn exec_target(&self) -> &ExecTarget {
        &self.exec_target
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

    /// Records the background supervision tasks watching this Session.
    ///
    /// Called once, after a Session becomes live and its Service statuses are
    /// published. The tasks stop themselves when they see [`Entry::is_ended`].
    pub(crate) fn set_supervisors(&self, handles: Vec<JoinHandle<()>>) {
        let mut slot = self.supervisor_slot();
        // `end` may have run between create publishing its statuses and this
        // call. Holding the slot while checking closes the race: either `end`
        // aborts these handles after we release it, or we see the ended entry
        // and abort them here.
        if self.is_ended() {
            drop(slot);
            for handle in handles {
                handle.abort();
            }
            return;
        }
        slot.extend(handles);
    }

    /// Aborts every supervision task, leaving the recorded statuses in place.
    ///
    /// Teardown calls this before touching any container so no supervisor can
    /// observe or fight a resource being removed.
    pub(crate) fn abort_supervisors(&self) {
        let mut slot = self.supervisor_slot();
        let handles = std::mem::take(&mut *slot);
        drop(slot);
        for handle in handles {
            handle.abort();
        }
    }

    /// Locks the supervision-task slot, recovering from a poisoned lock.
    fn supervisor_slot(&self) -> MutexGuard<'_, Vec<JoinHandle<()>>> {
        self.supervisors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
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
