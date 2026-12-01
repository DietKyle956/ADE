//! The `service_restart` Tool: recreate one Service of a live Session.
//!
//! `service_restart` names a Service the Session declares. Its supervisor is
//! stopped first, then the Service's container is stopped if it is running,
//! removed, recreated from the stored Workspace configuration, started, and
//! awaited under the Session readiness deadline. Every other Service in the
//! Session is left untouched.
//!
//! Restarting the app Service re-resolves the setup cache key: when the
//! Workspace's lockfiles now hash to a different key, the new key's volumes
//! are created, the app container is recreated against them, and setup runs
//! again before readiness. An unchanged key restarts the container without
//! rerunning setup, and a backing Service never reruns setup.
//!
//! The Session's lifecycle lock is held for the whole restart, so a concurrent
//! `end` waits for a consistent Environment; the new supervisor is installed
//! before the lock is released, so an `end` that lands afterwards aborts it
//! exactly like the original supervisors.

use std::sync::Arc;

use serde_json::json;
use tessik_protocol::{
    INVALID_CONFIG, Outcome, PROVISION_FAILED, SERVICE_NOT_FOUND, ServiceRestartParams,
    ServiceStatus, SessionId, ToolError,
};
use tokio::sync::OwnedMutexGuard;

use crate::config::ServiceRole;
use crate::runtime::ContainerStatus;

use super::cache::SetupCache;
use super::provision::{self, ProvisionFailure, ServiceRun};
use super::registry::{EntryState, Phase};
use super::{Sessions, logs, readiness, supervision, unknown_session};

impl Sessions {
    /// Restarts one named Service of a live Session and waits for readiness.
    ///
    /// A missing or ended Session reports `unknown_session`; a Session that is
    /// not live reports `provision_failed` with step `lifecycle`, whereas
    /// `exec` reports `exec_failed` for such a Session. A Service the
    /// Session does not declare reports `service_not_found` before the runtime
    /// is touched. Runtime failures during the restart and a failed setup rerun
    /// leave the Service `failed`, the Session `degraded`, and answer
    /// `provision_failed` or `setup_failed`; a Service that misses the
    /// readiness deadline answers `degraded` with its `starting` status.
    pub async fn restart(
        &self,
        session_id: SessionId,
        params: &ServiceRestartParams,
    ) -> Outcome<ServiceStatus> {
        let Some(entry) = self.inner.registry.get(&session_id) else {
            return Outcome::error(unknown_session(session_id));
        };

        // Hold the lifecycle lock for the whole restart: `end` must never tear
        // down a half-recreated Service, and the replacement supervisor is
        // installed before the lock is released.
        let mut state = entry.lock().await;
        match state.phase {
            Phase::Ended => return Outcome::error(unknown_session(session_id)),
            Phase::Provisioning | Phase::Failed => {
                return Outcome::error(not_live(session_id));
            }
            Phase::Live => {}
        }

        let config = entry.config();
        let Some(service) = config
            .services
            .iter()
            .find(|service| service.name == params.service)
        else {
            // The Session is unchanged, and the runtime is never consulted.
            return Outcome::error(service_not_found(session_id, &params.service));
        };

        // Stop the supervisor watching this Service before touching its
        // container, so the old task cannot observe or fight the restart. The
        // tasks watching every other Service keep running.
        entry.abort_supervisor(&params.service);

        // Seed a fresh run from the stored configuration, carrying the state
        // supervision published: the restart count survives, and the log tail
        // is replaced by whatever the restarted container reports.
        let mut run = state
            .plan
            .services(config)
            .into_iter()
            .find(|run| run.service.name == params.service)
            .expect("the named service is declared in the validated config");
        if let Some(published) = state
            .services
            .iter()
            .find(|status| status.name == params.service)
        {
            run.restart_count = published.restart_count;
            run.log_tail = published.log_tail.clone();
        }
        run.log_seen = 0;
        run.ready = false;

        // Holds the cache that was committed before a changed key replaced it,
        // so any pre-readiness failure can roll the recorded key back.
        let mut previous_cache: Option<SetupCache> = None;

        let runtime = match self.inner.runtime.get().await {
            Ok(runtime) => runtime,
            Err(error) => {
                let failure = provision::failure("runtime", Some(params.service.clone()), error);
                return failed(
                    &mut state,
                    &mut run,
                    &failure,
                    session_id,
                    previous_cache.take(),
                );
            }
        };

        // Only the app Service can have a setup cache. A changed key means the
        // Workspace's lockfiles hash differently now: provision the new key's
        // volumes, recreate the app container against them, and rerun setup.
        let mut rerun_setup = false;
        let mut _cache_guard: Option<OwnedMutexGuard<()>> = None;
        if service.role == ServiceRole::App {
            let cache =
                match SetupCache::new(state.plan.cache.workspace(), config, &self.inner.data_dir) {
                    Ok(cache) => cache,
                    Err(error) => {
                        // An unreadable lockfile leaves the Service failed and
                        // reports the same `invalid_config` shape as create.
                        let message = error.to_string();
                        mark_failed(&mut state, &mut run, message.clone());
                        return Outcome::error(ToolError::with_data(
                            INVALID_CONFIG,
                            message,
                            error.data(),
                        ));
                    }
                };
            if cache.key() != state.plan.cache.key() {
                // Serialize against every other provisioning of this key: the
                // volumes are shared, so setup must never mutate them
                // concurrently. The guard is held through the setup rerun.
                let lock = self.inner.cache_lock(cache.key());
                _cache_guard = Some(lock.lock_owned().await);

                previous_cache = Some(std::mem::replace(&mut state.plan.cache, cache));
                rerun_setup = true;
            }
        }

        // Every runtime step for the named Service reports through `failed`,
        // which rolls the setup cache back to `previous_cache` so a retried
        // restart still sees a changed key and reruns setup instead of starting
        // against half-populated volumes.
        let provisioned = async {
            if rerun_setup {
                let labels = provision::cache_labels(&state.plan);
                for volume in state.plan.cache.volumes() {
                    runtime
                        .create_volume(&volume.name, &labels)
                        .await
                        .map_err(|error| {
                            provision::failure("volume", Some(params.service.clone()), error)
                        })?;
                }
            }

            // Inspect only to decide whether a stop is needed: a created,
            // paused, or already exited container is removed as-is.
            match runtime.inspect_container(&run.container).await {
                Ok(container) if container.status == ContainerStatus::Running => {
                    runtime
                        .stop_container(&run.container, supervision::STOP_TIMEOUT)
                        .await
                        .map_err(|error| {
                            provision::failure("stop", Some(params.service.clone()), error)
                        })?;
                }
                Ok(_) => {}
                Err(error) => {
                    return Err(provision::failure(
                        "inspect",
                        Some(params.service.clone()),
                        error,
                    ));
                }
            }

            runtime
                .remove_container(&run.container)
                .await
                .map_err(|error| {
                    provision::failure("remove", Some(params.service.clone()), error)
                })?;

            let spec = provision::container_spec(&run, &state.plan);
            runtime.create_container(&spec).await.map_err(|error| {
                provision::failure("create", Some(params.service.clone()), error)
            })?;
            runtime
                .start_container(&run.container)
                .await
                .map_err(|error| {
                    provision::failure("start", Some(params.service.clone()), error)
                })?;
            match runtime.inspect_container(&run.container).await {
                Ok(container) => run.host_ports = container.ports,
                Err(error) => {
                    return Err(provision::failure(
                        "inspect",
                        Some(params.service.clone()),
                        error,
                    ));
                }
            }

            if rerun_setup {
                provision::run_setup(&runtime, config, &state.plan, &mut run, &state.plan.log_dir)
                    .await?;
            }

            Ok(())
        }
        .await;

        if let Err(failure) = provisioned {
            return failed(
                &mut state,
                &mut run,
                &failure,
                session_id,
                previous_cache.take(),
            );
        }

        // The runtime sequence and setup rerun succeeded: keep the new key's
        // cache so a later readiness failure does not force setup to rerun.
        let _ = previous_cache.take();

        readiness::wait_until_ready(std::slice::from_mut(&mut run), self.inner.readiness_timeout)
            .await;
        readiness::report_exited(&runtime, std::slice::from_mut(&mut run)).await;
        let captured = logs::capture(
            &runtime,
            &run.container,
            &state.plan.log_dir,
            &run.service.name,
            &mut run.log_seen,
        )
        .await;
        run.log_tail = logs::tail(&captured);

        let status = publish(&mut state, &run);
        let ready = run.ready;

        // Install the replacement supervisor while the lifecycle lock is still
        // held. An `end` that raced this restart either sees `is_ended` here
        // and aborts the handle, or waits for this lock and aborts it during
        // its own teardown. A Service that exited before readiness is failed,
        // and `create` never supervises failed Services; match that here.
        if !run.failed {
            let handle = supervision::spawn_one(
                Arc::clone(&runtime),
                Arc::clone(&entry),
                run,
                state.plan.log_dir.clone(),
                self.inner.supervision,
                self.inner.readiness_timeout,
            );
            entry.insert_supervisor(&params.service, handle);
        }
        drop(state);

        if ready {
            Outcome::ok(status)
        } else {
            Outcome::degraded(status)
        }
    }
}

/// Builds the `provision_failed` error for a Session that is not live.
fn not_live(session_id: SessionId) -> ToolError {
    ToolError::with_data(
        PROVISION_FAILED,
        format!("restart failed for session {session_id}: session is not live"),
        json!({
            "session_id": session_id.to_string(),
            "step": "lifecycle",
            "detail": "session is not live",
        }),
    )
}

/// Builds the `service_not_found` error for a Service the Session lacks.
fn service_not_found(session_id: SessionId, service: &str) -> ToolError {
    ToolError::with_data(
        SERVICE_NOT_FOUND,
        format!("service `{service}` is not declared in this session"),
        json!({
            "session_id": session_id.to_string(),
            "service": service,
        }),
    )
}

/// Publishes the run's latest status and refreshes the Session state.
fn publish(state: &mut EntryState, run: &ServiceRun) -> ServiceStatus {
    let status = run.status();
    match state
        .services
        .iter()
        .position(|existing| existing.name == status.name)
    {
        Some(index) => state.services[index] = status.clone(),
        None => state.services.push(status.clone()),
    }
    state.session_state = supervision::session_state_of(&state.services);
    status
}

/// Marks the Service failed with `detail` and publishes it.
fn mark_failed(state: &mut EntryState, run: &mut ServiceRun, detail: String) {
    run.ready = false;
    run.failed = true;
    run.last_error = Some(detail);
    publish(state, run);
}

/// Marks the Service failed and builds the domain error for `failure`.
///
/// Every pre-readiness failure path reports through here so the published
/// Service is `failed` with its `last_error`, the Session is `degraded`, and no
/// supervisor is respawned for the Service. When `previous` holds the cache a
/// changed key replaced, the recorded cache is rolled back so a retried restart
/// still sees a changed key and reruns setup.
fn failed(
    state: &mut EntryState,
    run: &mut ServiceRun,
    failure: &ProvisionFailure,
    session_id: SessionId,
    previous: Option<SetupCache>,
) -> Outcome<ServiceStatus> {
    if let Some(previous) = previous {
        state.plan.cache = previous;
    }
    mark_failed(state, run, failure.message());
    Outcome::error(ToolError::with_data(
        failure.code(),
        failure.message(),
        failure.data(session_id),
    ))
}
