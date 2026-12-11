//! The Session's published Service records and the state derived from them.
//!
//! The Roster is the single renderer and the single derivation: it turns a
//! working [`ServiceRun`] into the [`ServiceStatus`] a Session result carries,
//! and derives the Session state from the records in one place. `create` seeds
//! it and builds its result from a snapshot, and supervision publishes every
//! live transition through [`Roster::publish`] and [`Roster::mark_failed`].
//! Restart reseeds the named working record through [`Roster::reseed`] before
//! touching the runtime, then publishes it through the same methods. `end`
//! still writes its exited records through the entry compatibility calls until
//! ADE-34 moves it onto the Roster.
//!
//! It is synchronous: no awaits, no locks, no shared ownership. A Roster is
//! owned by the Session entry and is reached only while the Session lifecycle
//! lock is held, so it needs no lock of its own.

use tessik_protocol::{ServiceState, ServiceStatus, SessionState};

use super::provision::ServiceRun;

/// The published Service records of one Session and its derived state.
#[derive(Debug)]
pub(crate) struct Roster {
    records: Vec<ServiceStatus>,
    state: SessionState,
}

/// A detached copy of a Roster's published records and derived state.
///
/// Later publishes never reach a snapshot that was already taken, so a caller
/// can hold one across work that changes the Roster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RosterSnapshot {
    /// State derived from the records at snapshot time.
    pub(crate) state: SessionState,
    /// Published records, in declaration order.
    pub(crate) services: Vec<ServiceStatus>,
}

impl Roster {
    /// Creates an unseeded roster.
    ///
    /// An unseeded roster publishes nothing, and an empty roster is degraded.
    pub(crate) fn new() -> Self {
        Self {
            records: Vec::new(),
            state: SessionState::Degraded,
        }
    }

    /// Replaces every published record with one rendered from `runs`.
    ///
    /// Records follow slice order, so declaration order is preserved. Seeding
    /// is the Session-creation renderer: a ready run clears its `last_error`
    /// because readiness superseded the failure that preceded it.
    pub(crate) fn seed(&mut self, runs: &[ServiceRun]) {
        self.records = runs
            .iter()
            .map(|run| {
                let last_error = if run.ready {
                    None
                } else {
                    run.last_error.clone()
                };
                record(run, last_error)
            })
            .collect();
        self.state = derive_state(&self.records);
    }

    /// Publishes a working run's latest status and re-derives the Session.
    ///
    /// The record with the same name is replaced in place: publishing never
    /// reorders records and never grows the roster. Unlike [`seed`], a ready
    /// run keeps its `last_error`, because a recovered Service retains the
    /// crash detail that preceded its recovery.
    ///
    /// A name that was never seeded violates the Roster's invariant that it
    /// holds exactly the declared Services in declaration order. Appending
    /// would invent a record and inserting would change that order, so both
    /// are rejected loudly instead of corrupting the published records.
    ///
    /// [`seed`]: Roster::seed
    pub(crate) fn publish(&mut self, run: &ServiceRun) -> &ServiceStatus {
        let next = record(run, run.last_error.clone());
        let index = self.index_of(&next.name);
        self.records[index] = next;
        self.state = derive_state(&self.records);
        &self.records[index]
    }

    /// Carries the published record's restart count and log tail onto a fresh
    /// working run for a manual restart.
    ///
    /// The run's `log_seen` resets because the persisted log belongs to the
    /// old container, and it is no longer ready until the new container passes
    /// readiness. Nothing is published here: the caller decides when the
    /// restarted Service becomes visible. The run's failure detail is left
    /// untouched, as are the published records and the Session state.
    ///
    /// A name that was never seeded violates the Roster's invariant; in debug
    /// builds that is asserted, and in release the call is a no-op.
    pub(crate) fn reseed(&mut self, run: &mut ServiceRun) {
        let Some(index) = self
            .records
            .iter()
            .position(|record| record.name == run.service.name)
        else {
            debug_assert!(
                false,
                "roster reseed for Service `{}` before it was seeded",
                run.service.name
            );
            return;
        };
        run.restart_count = self.records[index].restart_count;
        run.log_tail = self.records[index].log_tail.clone();
        run.log_seen = 0;
        run.ready = false;
    }

    /// Marks one Service failed with `detail` and publishes its record.
    ///
    /// The working run is updated first, so a later publish of it renders the
    /// same failed state with the current restart count.
    pub(crate) fn mark_failed(&mut self, run: &mut ServiceRun, detail: String) -> &ServiceStatus {
        run.ready = false;
        run.failed = true;
        run.last_error = Some(detail);
        self.publish(run)
    }

    /// Replaces the published record named `status.name` with `status` and
    /// re-derives the Session state.
    ///
    /// Compatibility surface for `end`, its only remaining caller: `end`
    /// writes its exited records back through this, and ADE-34 replaces that
    /// call with [`close`].
    ///
    /// # Panics
    ///
    /// Panics when no record has that name: writing an unseeded record is an
    /// internal invariant violation, not a recoverable condition.
    ///
    /// [`close`]: Roster::close
    pub(crate) fn replace_published(&mut self, status: ServiceStatus) -> &ServiceStatus {
        let index = self.index_of(&status.name);
        self.records[index] = status;
        self.state = derive_state(&self.records);
        &self.records[index]
    }

    /// Ends every Service and the Session, returning the final snapshot.
    ///
    /// A failed Service stays failed: its exit is why it will never run again.
    /// Every other Service becomes exited. Closing is idempotent and terminal.
    pub(crate) fn close(&mut self) -> RosterSnapshot {
        for record in &mut self.records {
            if record.state != ServiceState::Failed {
                record.state = ServiceState::Exited;
            }
        }
        self.state = SessionState::Ended;
        self.snapshot()
    }

    /// Returns the index of the published record named `name`.
    ///
    /// # Panics
    ///
    /// Panics when no such record exists: publishing an unseeded name is an
    /// internal invariant violation, not a recoverable condition.
    fn index_of(&self, name: &str) -> usize {
        match self.records.iter().position(|record| record.name == name) {
            Some(index) => index,
            None => {
                panic!("roster publish for Service `{name}` before it was seeded");
            }
        }
    }

    /// Returns a detached copy of the published records and derived state.
    pub(crate) fn snapshot(&self) -> RosterSnapshot {
        RosterSnapshot {
            state: self.state,
            services: self.records.clone(),
        }
    }

    /// Returns the Session state derived from the published records.
    ///
    /// The derived state is kept on the Roster for the future `session.get`
    /// read path, which reads it under the same Session lifecycle lock.
    pub(crate) fn state(&self) -> SessionState {
        self.state
    }
}

/// Renders one run as a published record with the given last error.
fn record(run: &ServiceRun, last_error: Option<String>) -> ServiceStatus {
    ServiceStatus {
        name: run.service.name.clone(),
        role: run.role,
        state: if run.ready {
            ServiceState::Ready
        } else if run.failed {
            ServiceState::Failed
        } else {
            ServiceState::Starting
        },
        endpoint: endpoint(run),
        restart_count: run.restart_count,
        last_error,
        log_tail: run.log_tail.clone(),
    }
}

/// Derives the loopback endpoint a run published, when it published one.
fn endpoint(run: &ServiceRun) -> Option<String> {
    run.readiness_port
        .and_then(|port| run.host_ports.get(&port).copied())
        .map(|host| format!("http://127.0.0.1:{host}"))
}

/// Derives a Session's state from its published records.
///
/// Any failed Service degrades the Session. A non-empty roster whose Services
/// are all ready is ready; an empty or partly starting roster is degraded.
fn derive_state(records: &[ServiceStatus]) -> SessionState {
    if records
        .iter()
        .any(|record| record.state == ServiceState::Failed)
    {
        return SessionState::Degraded;
    }
    if !records.is_empty()
        && records
            .iter()
            .all(|record| record.state == ServiceState::Ready)
    {
        return SessionState::Ready;
    }
    SessionState::Degraded
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use tessik_protocol::{ServiceRole as WireRole, ServiceState, ServiceStatus, SessionState};

    use crate::config::{ServiceConfig, ServiceRole as ConfigRole};

    use super::{Roster, ServiceRun};

    /// A minimal Service configuration; the Roster only reads the name.
    fn service(name: &str) -> ServiceConfig {
        ServiceConfig {
            name: name.to_owned(),
            role: ConfigRole::Backing,
            image: None,
            command: Vec::new(),
            ports: Vec::new(),
            env: BTreeMap::new(),
            depends_on: Vec::new(),
            readiness: None,
            health: None,
        }
    }

    /// A starting Service run with no observed failures or restarts.
    fn run(name: &str) -> ServiceRun {
        ServiceRun {
            service: service(name),
            role: WireRole::Backing,
            container: format!("tessik-{name}"),
            readiness_port: None,
            host_ports: BTreeMap::new(),
            ready: false,
            failed: false,
            last_error: None,
            log_tail: String::new(),
            log_seen: 0,
            restart_count: 0,
        }
    }

    #[test]
    fn seed_all_ready_is_ready() {
        let mut app = run("app");
        app.role = WireRole::App;
        app.ready = true;
        let mut db = run("db");
        db.ready = true;

        let mut roster = Roster::new();
        roster.seed(&[app, db]);
        let snapshot = roster.snapshot();

        assert_eq!(snapshot.state, SessionState::Ready);
        let names: Vec<&str> = snapshot
            .services
            .iter()
            .map(|record| record.name.as_str())
            .collect();
        assert_eq!(names, ["app", "db"]);
    }

    #[test]
    fn seed_with_a_failure_is_degraded() {
        let mut web = run("web");
        web.ready = true;
        let mut db = run("db");
        db.failed = true;
        db.last_error = Some("container exited with code 1".to_owned());

        let mut roster = Roster::new();
        roster.seed(&[web, db]);
        let snapshot = roster.snapshot();

        assert_eq!(snapshot.state, SessionState::Degraded);
        assert_eq!(snapshot.services[1].state, ServiceState::Failed);
        assert_eq!(
            snapshot.services[1].last_error.as_deref(),
            Some("container exited with code 1")
        );
    }

    #[test]
    fn publish_failure_degrades() {
        let mut web = run("web");
        web.ready = true;
        let mut roster = Roster::new();
        roster.seed(&[web]);

        let mut working = run("web");
        working.failed = true;
        working.last_error = Some("container exited".to_owned());
        let published = roster.publish(&working).clone();

        assert_eq!(published.state, ServiceState::Failed);
        assert_eq!(published.last_error.as_deref(), Some("container exited"));
        assert_eq!(roster.snapshot().state, SessionState::Degraded);
    }

    #[test]
    fn publish_recovery_restores_ready() {
        let mut roster = Roster::new();
        roster.seed(&[run("web")]);

        let mut recovered = run("web");
        recovered.ready = true;
        let published = roster.publish(&recovered).clone();

        assert_eq!(published.state, ServiceState::Ready);
        assert_eq!(roster.snapshot().state, SessionState::Ready);
    }

    #[test]
    fn seed_clears_last_error_on_ready_while_publish_preserves_it() {
        let mut recovered = run("web");
        recovered.ready = true;
        recovered.last_error = Some("earlier probe timed out".to_owned());
        let mut roster = Roster::new();
        roster.seed(&[recovered]);
        assert_eq!(roster.snapshot().services[0].last_error, None);

        let mut roster = Roster::new();
        roster.seed(&[run("db")]);
        let mut late = run("db");
        late.ready = true;
        late.last_error = Some("earlier probe timed out".to_owned());
        let published = roster.publish(&late).clone();

        assert_eq!(
            published.last_error.as_deref(),
            Some("earlier probe timed out")
        );
    }

    #[test]
    fn publish_replaces_in_place_without_reordering() {
        let mut roster = Roster::new();
        roster.seed(&[run("app"), run("db"), run("cache")]);
        let before = roster.snapshot();

        let mut cache = run("cache");
        cache.ready = true;
        roster.publish(&cache);
        let after = roster.snapshot();

        let names: Vec<&str> = after
            .services
            .iter()
            .map(|record| record.name.as_str())
            .collect();
        assert_eq!(names, ["app", "db", "cache"]);
        assert_eq!(after.services[..2], before.services[..2]);
        // Two Services are still starting while one is ready, so the mixed
        // case derives degraded rather than ready.
        assert_eq!(after.state, SessionState::Degraded);
    }

    #[test]
    fn mark_failed_is_terminal() {
        let mut roster = Roster::new();
        let mut seeded = run("web");
        seeded.ready = true;
        roster.seed(&[seeded]);

        let mut working = run("web");
        working.ready = true;
        let published = roster
            .mark_failed(&mut working, "health probe failed".to_owned())
            .clone();

        assert_eq!(published.state, ServiceState::Failed);
        assert_eq!(published.last_error.as_deref(), Some("health probe failed"));
        assert_eq!(roster.snapshot().state, SessionState::Degraded);

        let republished = roster.publish(&working).clone();
        assert_eq!(republished.state, ServiceState::Failed);

        let closed = roster.close();
        assert_eq!(closed.services[0].state, ServiceState::Failed);
    }

    #[test]
    fn reseed_carries_restart_count_and_log_tail_without_publishing() {
        let mut published = run("web");
        published.ready = true;
        published.restart_count = 2;
        published.log_tail = "old".to_owned();
        let mut roster = Roster::new();
        roster.seed(&[published]);
        let before = roster.snapshot();

        let mut fresh = run("web");
        fresh.ready = true;
        fresh.log_tail = "new".to_owned();
        fresh.log_seen = 42;
        fresh.last_error = Some("stale".to_owned());
        roster.reseed(&mut fresh);

        assert_eq!(fresh.restart_count, 2);
        assert_eq!(fresh.log_tail, "old");
        assert_eq!(fresh.log_seen, 0);
        assert!(!fresh.ready);
        assert_eq!(fresh.last_error.as_deref(), Some("stale"));
        assert_eq!(roster.snapshot(), before);
    }

    #[test]
    fn close_keeps_failed_and_exits_others() {
        let mut ready = run("app");
        ready.ready = true;
        let starting = run("cache");
        let mut failed = run("db");
        failed.failed = true;
        failed.last_error = Some("crashed".to_owned());
        let mut roster = Roster::new();
        roster.seed(&[ready, starting, failed]);

        let closed = roster.close();

        let states: Vec<ServiceState> = closed.services.iter().map(|record| record.state).collect();
        assert_eq!(
            states,
            [
                ServiceState::Exited,
                ServiceState::Exited,
                ServiceState::Failed
            ]
        );
        assert_eq!(closed.state, SessionState::Ended);
    }

    #[test]
    fn close_is_idempotent() {
        let mut ready = run("app");
        ready.ready = true;
        let mut failed = run("db");
        failed.failed = true;
        let mut roster = Roster::new();
        roster.seed(&[ready, failed]);

        let first = roster.close();
        let second = roster.close();

        assert_eq!(first, second);
    }

    #[test]
    fn snapshot_is_independent_of_later_publishes() {
        let mut web = run("web");
        web.ready = true;
        let mut roster = Roster::new();
        roster.seed(&[web]);
        let before = roster.snapshot();

        let mut changed = run("web");
        changed.failed = true;
        changed.last_error = Some("crashed".to_owned());
        roster.publish(&changed);

        assert_eq!(before.services[0].state, ServiceState::Ready);
        assert_eq!(before.services[0].last_error, None);
        assert_eq!(before.state, SessionState::Ready);
    }

    #[test]
    fn rendering_derives_every_field_from_the_working_record() {
        let mut ready = run("app");
        ready.role = WireRole::App;
        ready.ready = true;
        ready.last_error = Some("earlier probe timed out".to_owned());
        ready.readiness_port = Some(8080);
        ready.host_ports.insert(8080, 32768);
        ready.restart_count = 3;
        ready.log_tail = "ready tail".to_owned();

        let mut failed = run("db");
        failed.failed = true;
        failed.last_error = Some("container exited with code 1".to_owned());
        failed.restart_count = 1;
        failed.log_tail = "failed tail".to_owned();

        let mut starting = run("cache");
        starting.log_tail = "starting tail".to_owned();

        let runs = [ready, failed, starting];
        let mut roster = Roster::new();
        roster.seed(&runs);

        // Seeding supersedes the ready Service's earlier failure, so its
        // record carries no last error.
        let seeded_app = ServiceStatus {
            name: "app".to_owned(),
            role: WireRole::App,
            state: ServiceState::Ready,
            endpoint: Some("http://127.0.0.1:32768".to_owned()),
            restart_count: 3,
            last_error: None,
            log_tail: "ready tail".to_owned(),
        };
        let db = ServiceStatus {
            name: "db".to_owned(),
            role: WireRole::Backing,
            state: ServiceState::Failed,
            endpoint: None,
            restart_count: 1,
            last_error: Some("container exited with code 1".to_owned()),
            log_tail: "failed tail".to_owned(),
        };
        let cache = ServiceStatus {
            name: "cache".to_owned(),
            role: WireRole::Backing,
            state: ServiceState::Starting,
            endpoint: None,
            restart_count: 0,
            last_error: None,
            log_tail: "starting tail".to_owned(),
        };

        assert_eq!(
            roster.snapshot().services,
            vec![seeded_app.clone(), db.clone(), cache.clone()]
        );

        for run in &runs {
            roster.publish(run);
        }

        // Publishing preserves a ready Service's recorded failure, unlike
        // seeding; the backing Services keep their seeded records.
        let published_app = ServiceStatus {
            last_error: Some("earlier probe timed out".to_owned()),
            ..seeded_app
        };
        let after = roster.snapshot();
        assert_eq!(after.services, vec![published_app, db, cache]);
        assert_eq!(after.state, SessionState::Degraded);
    }

    #[test]
    fn empty_roster_is_degraded() {
        let roster = Roster::new();
        assert_eq!(roster.state(), SessionState::Degraded);
        let snapshot = roster.snapshot();

        assert_eq!(snapshot.state, SessionState::Degraded);
        assert!(snapshot.services.is_empty());
    }
}
