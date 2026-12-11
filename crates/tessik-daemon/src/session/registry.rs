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
use tokio::task::JoinHandle;

use crate::config::WorkspaceConfig;

use super::provision::{Plan, ServiceRun};
use super::roster::Roster;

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
    /// Names and paths computed when the Session was created.
    ///
    /// Kept so a later `service_restart` can recreate one container with the
    /// same name, network, and cache volumes, and can replace the setup cache
    /// with the key the Workspace's lockfiles resolve to now.
    pub(crate) plan: Plan,
    /// The Session's published Service records and derived state.
    ///
    /// The roster is the single store: create seeds it, and supervision
    /// publishes every live transition through [`Entry::publish`] and
    /// [`Entry::mark_failed`]. Restart and `end` still read and write it
    /// through the temporary compatibility methods below.
    pub(crate) roster: Roster,
}

impl EntryState {
    /// Returns a detached copy of the published Service records.
    ///
    /// Temporary compatibility surface for ADE-31: the only remaining reader
    /// is `end`, which moves onto the Roster and deletes this in ADE-34.
    pub(crate) fn published_services(&self) -> Vec<ServiceStatus> {
        self.roster.snapshot().services
    }

    /// Returns a detached copy of the published record named `name`.
    ///
    /// Temporary compatibility surface for ADE-31: the only remaining reader
    /// is `service_restart`, which moves onto the Roster and deletes this in
    /// ADE-33.
    pub(crate) fn published_service(&self, name: &str) -> Option<ServiceStatus> {
        self.roster
            .snapshot()
            .services
            .into_iter()
            .find(|status| status.name == name)
    }

    /// Replaces the published record named `status.name` with `status`.
    ///
    /// Temporary compatibility surface for ADE-31: `service_restart` writes
    /// its restarted record back through this, and ADE-33 replaces that use
    /// with [`Entry::publish`] and [`Entry::mark_failed`]. `end` also writes
    /// its exited records back through this, and ADE-34 replaces that use with
    /// the Roster's `close`.
    pub(crate) fn replace_published(&mut self, status: ServiceStatus) {
        self.roster.replace_published(status);
    }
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
    /// Validated Workspace configuration the Session was created from.
    config: WorkspaceConfig,
    state: Arc<AsyncMutex<EntryState>>,
    ended: AtomicBool,
    /// Background health supervision tasks, keyed by Service name.
    supervisors: Mutex<HashMap<String, JoinHandle<()>>>,
}

impl Entry {
    /// Registers a new Session in the provisioning phase.
    pub(crate) fn new(
        workspace: String,
        name: Option<String>,
        exec_target: ExecTarget,
        config: WorkspaceConfig,
        plan: Plan,
    ) -> Self {
        Self {
            workspace,
            name,
            exec_target,
            config,
            state: Arc::new(AsyncMutex::new(EntryState {
                phase: Phase::Provisioning,
                resources: Resources::default(),
                plan,
                roster: Roster::new(),
            })),
            ended: AtomicBool::new(false),
            supervisors: Mutex::new(HashMap::new()),
        }
    }

    /// Returns the container and default working directory for `exec`.
    pub(crate) fn exec_target(&self) -> &ExecTarget {
        &self.exec_target
    }

    /// Returns the validated Workspace configuration the Session runs.
    ///
    /// `service_restart` reads it to find the named Service and to resolve the
    /// setup cache key the Workspace's lockfiles hash to now.
    pub(crate) fn config(&self) -> &WorkspaceConfig {
        &self.config
    }

    /// Locks this Session's lifecycle state.
    ///
    /// `create` holds this guard for the whole provisioning run, so a
    /// concurrent `end` waits for a consistent Environment before tearing it
    /// down.
    pub(crate) async fn lock(&self) -> OwnedMutexGuard<EntryState> {
        Arc::clone(&self.state).lock_owned().await
    }

    /// Publishes a working run's observed status through the Roster.
    ///
    /// Acquires this Session's lifecycle lock once, calls the synchronous
    /// Roster, and releases the guard before returning. Supervision never holds
    /// the lock across a readiness probe, container inspection, or log capture.
    pub(crate) async fn publish(&self, run: &ServiceRun) {
        let mut state = self.lock().await;
        state.roster.publish(run);
    }

    /// Marks one Service failed with `detail` and publishes its record.
    ///
    /// Same single-acquisition discipline as [`Entry::publish`].
    pub(crate) async fn mark_failed(&self, run: &mut ServiceRun, detail: String) {
        let mut state = self.lock().await;
        state.roster.mark_failed(run, detail);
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
    pub(crate) fn set_supervisors(&self, handles: Vec<(String, JoinHandle<()>)>) {
        let mut slot = self.supervisor_slot();
        // `end` may have run between create publishing its statuses and this
        // call. Holding the slot while checking closes the race: either `end`
        // aborts these handles after we release it, or we see the ended entry
        // and abort them here.
        if self.is_ended() {
            drop(slot);
            for (_, handle) in handles {
                handle.abort();
            }
            return;
        }
        slot.extend(handles);
    }

    /// Records the supervision task watching one Service.
    ///
    /// `service_restart` replaces a single Service's supervisor after it
    /// restarts that Service. The same ended check as [`Entry::set_supervisors`]
    /// closes the race with a concurrent `end`: the handle is aborted instead
    /// of recorded when the Session already ended.
    pub(crate) fn insert_supervisor(&self, service: &str, handle: JoinHandle<()>) {
        let mut slot = self.supervisor_slot();
        if self.is_ended() {
            drop(slot);
            handle.abort();
            return;
        }
        slot.insert(service.to_owned(), handle);
    }

    /// Aborts the supervision task watching one Service, if any.
    ///
    /// `service_restart` calls this before touching that Service's container
    /// so the old supervisor cannot observe or fight the restart.
    pub(crate) fn abort_supervisor(&self, service: &str) {
        let handle = {
            let mut slot = self.supervisor_slot();
            slot.remove(service)
        };
        if let Some(handle) = handle {
            handle.abort();
        }
    }

    /// Aborts every supervision task, leaving the recorded statuses in place.
    ///
    /// Teardown calls this before touching any container so no supervisor can
    /// observe or fight a resource being removed.
    pub(crate) fn abort_supervisors(&self) {
        let handles = {
            let mut slot = self.supervisor_slot();
            std::mem::take(&mut *slot)
        };
        for (_, handle) in handles {
            handle.abort();
        }
    }

    /// Locks the supervision-task map, recovering from a poisoned lock.
    fn supervisor_slot(&self) -> MutexGuard<'_, HashMap<String, JoinHandle<()>>> {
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
