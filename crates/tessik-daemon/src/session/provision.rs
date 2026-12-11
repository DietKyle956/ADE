//! Building a Session's Environment from a validated Workspace config.
//!
//! Provisioning and Session teardown own different resources. Provisioning
//! creates the Session's private network and one labelled container per
//! Service, starts the app, runs setup inside it when the cache says setup did
//! not already complete, and starts the remaining Services in declaration
//! order. The cache volumes are workspace-scoped, not Session-scoped: they
//! carry setup state across Sessions and outlive `session.end` by design.
//! Every Session-scoped resource is recorded on [`Resources`] as soon as it
//! exists so a later failure can tear down exactly what was created.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use tessik_protocol::ServiceRole as WireRole;
use tessik_protocol::{PROVISION_FAILED, SETUP_FAILED, ServiceState, ServiceStatus, SessionId};

use crate::config::{
    ConfigError, ServiceConfig, ServiceRole as ConfigRole, WORKSPACE_MOUNT, WorkspaceConfig,
};
use crate::runtime::{
    ContainerSpec, ContainerStatus, Labels, Mount, ROLE_LABEL, Runtime, RuntimeError,
    SERVICE_LABEL, SESSION_LABEL, WORKSPACE_LABEL,
};

use super::cache::{CACHE_KEY_LABEL, SetupCache, service_image};
use super::logs;
use super::registry::Resources;

/// Deadline for the workspace setup command.
const SETUP_TIMEOUT: Duration = Duration::from_secs(600);

/// Names and paths a Session uses, computed before any runtime call.
#[derive(Debug, Clone)]
pub(crate) struct Plan {
    /// Session these names belong to.
    pub(crate) session_id: SessionId,
    /// Canonical Workspace path, used for every label and the bind mount.
    ///
    /// `SessionData.workspace` still echoes the caller-supplied spelling; this
    /// value is the single spelling resources are labelled and mounted with.
    pub(crate) workspace: String,
    /// Private runtime network name.
    pub(crate) network: String,
    /// Workspace-scoped setup cache and its volumes.
    pub(crate) cache: SetupCache,
    /// Directory holding captured Service logs.
    pub(crate) log_dir: PathBuf,
}

impl Plan {
    /// Computes every per-Session name and the workspace's setup cache.
    ///
    /// Deriving the cache key reads the declared lockfiles, so this runs
    /// before the first runtime command; a Workspace whose lockfile cannot be
    /// read is rejected as an invalid configuration.
    pub(crate) fn new(
        session_id: SessionId,
        workspace: &str,
        config: &WorkspaceConfig,
        data_dir: &Path,
    ) -> Result<Self, ConfigError> {
        let id = session_id.to_string();
        let cache = SetupCache::new(workspace, config, data_dir)?;
        let workspace = cache.workspace().to_owned();
        Ok(Self {
            session_id,
            workspace,
            network: format!("tessik-{id}"),
            cache,
            log_dir: data_dir.join("sessions").join(&id).join("logs"),
        })
    }

    /// Returns the container name of one Service.
    pub(crate) fn container(&self, service: &str) -> String {
        format!("tessik-{}-{service}", self.session_id)
    }

    /// Builds the runtime state for every declared Service, in order.
    pub(crate) fn services(&self, config: &WorkspaceConfig) -> Vec<ServiceRun> {
        config
            .services
            .iter()
            .map(|service| ServiceRun {
                service: service.clone(),
                role: match service.role {
                    ConfigRole::App => WireRole::App,
                    ConfigRole::Backing => WireRole::Backing,
                },
                container: self.container(&service.name),
                readiness_port: readiness_port(service),
                host_ports: BTreeMap::new(),
                ready: false,
                failed: false,
                last_error: None,
                log_tail: String::new(),
                log_seen: 0,
                restart_count: 0,
            })
            .collect()
    }
}

/// One Service's configuration and observed runtime state.
#[derive(Debug)]
pub(crate) struct ServiceRun {
    /// Validated Service configuration.
    pub(crate) service: ServiceConfig,
    /// Role mirrored on the wire.
    pub(crate) role: WireRole,
    /// Container name.
    pub(crate) container: String,
    /// Container port the readiness probe uses, when there is one.
    pub(crate) readiness_port: Option<u16>,
    /// Published ports, container port to host port.
    pub(crate) host_ports: BTreeMap<u16, u16>,
    /// Whether the readiness probe succeeded.
    pub(crate) ready: bool,
    /// Whether the container was observed exited after readiness.
    pub(crate) failed: bool,
    /// Last readiness failure for a Service that is not ready.
    pub(crate) last_error: Option<String>,
    /// Bounded tail of this Service's captured log.
    pub(crate) log_tail: String,
    /// Bytes of the container's cumulative log already persisted.
    pub(crate) log_seen: usize,
    /// Restarts supervision has performed for this Service.
    ///
    /// Carried into the published status and preserved across a manual
    /// restart: a restarted Service keeps the count its supervisor observed.
    pub(crate) restart_count: u32,
}

impl ServiceRun {
    /// Renders the Service status carried by a create or end result.
    pub(crate) fn status(&self) -> ServiceStatus {
        let state = if self.ready {
            ServiceState::Ready
        } else if self.failed {
            ServiceState::Failed
        } else {
            ServiceState::Starting
        };
        let last_error = if self.ready {
            None
        } else {
            self.last_error.clone()
        };
        self.status_with(state, self.restart_count, last_error)
    }

    /// Renders a status for a live transition with an explicitly supplied
    /// state, restart count, and last error.
    ///
    /// The Service identity, endpoint, and log tail stay derived from this run.
    /// [`status`] is its only caller: a manual restart still renders through
    /// the working record until ADE-33 moves restart onto the Roster.
    ///
    /// [`status`]: ServiceRun::status
    pub(crate) fn status_with(
        &self,
        state: ServiceState,
        restart_count: u32,
        last_error: Option<String>,
    ) -> ServiceStatus {
        let endpoint = self
            .readiness_port
            .and_then(|port| self.host_ports.get(&port).copied())
            .map(|host| format!("http://127.0.0.1:{host}"));
        ServiceStatus {
            name: self.service.name.clone(),
            role: self.role,
            state,
            endpoint,
            restart_count,
            last_error,
            log_tail: self.log_tail.clone(),
        }
    }
}

/// Why provisioning stopped before a Session was live.
#[derive(Debug)]
pub(crate) enum ProvisionFailure {
    /// A runtime step failed.
    Provision {
        /// Step that failed, for example `network` or `create`.
        step: &'static str,
        /// Service the step acted on, when it names one.
        service: Option<String>,
        /// Driver message, including any stderr tail.
        detail: String,
    },
    /// The setup command exited nonzero inside the app container.
    Setup {
        /// Exit code reported by the setup command.
        exit_code: i32,
        /// Tail of the setup command's stderr.
        stderr_tail: String,
    },
}

impl ProvisionFailure {
    /// Returns the stable Tool error code for this failure.
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::Provision { .. } => PROVISION_FAILED,
            Self::Setup { .. } => SETUP_FAILED,
        }
    }

    /// Returns the operator-facing message for this failure.
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Provision {
                step,
                service,
                detail,
            } => match service {
                Some(service) => format!("{step} failed for service `{service}`: {detail}"),
                None => format!("{step} failed: {detail}"),
            },
            Self::Setup { exit_code, .. } => {
                format!("setup command exited with code {exit_code}")
            }
        }
    }

    /// Renders the structured detail carried on the wire.
    pub(crate) fn data(&self, session_id: SessionId) -> Value {
        match self {
            Self::Provision {
                step,
                service,
                detail,
            } => {
                let mut data = json!({"session_id": session_id, "step": step, "detail": detail});
                if let Some(service) = service {
                    data["service"] = json!(service);
                }
                data
            }
            Self::Setup {
                exit_code,
                stderr_tail,
            } => json!({
                "session_id": session_id,
                "exit_code": exit_code,
                "stderr_tail": stderr_tail,
            }),
        }
    }
}

/// Creates and starts a Session's Environment.
pub(crate) async fn provision(
    runtime: &Runtime,
    config: &WorkspaceConfig,
    plan: &Plan,
    resources: &mut Resources,
    runs: &mut [ServiceRun],
) -> Result<(), ProvisionFailure> {
    let labels = session_labels(plan);

    runtime
        .create_network(&plan.network, &labels)
        .await
        .map_err(|error| failure("network", None, error))?;
    resources.network = Some(plan.network.clone());

    let app_index = runs
        .iter()
        .position(|run| run.role == WireRole::App)
        .expect("validated config declares exactly one app service");

    // A complete cache for the current lockfiles means setup already ran
    // against these inputs and its volumes still hold the result. This is
    // resolved before creating the cache volumes: an idempotent create would
    // otherwise recreate a volume that disappeared and hide the staleness.
    let cached = plan
        .cache
        .completion_intact(runtime)
        .await
        .map_err(|error| failure("cache", Some(runs[app_index].service.name.clone()), error))?;

    let cache_labels = cache_labels(plan);
    for volume in plan.cache.volumes() {
        runtime
            .create_volume(&volume.name, &cache_labels)
            .await
            .map_err(|error| failure("volume", None, error))?;
    }

    let mut images: Vec<String> = Vec::new();
    for run in runs.iter() {
        let image = service_image(&run.service);
        if !images.contains(&image) {
            images.push(image);
        }
    }
    for image in images {
        runtime
            .pull(&image)
            .await
            .map_err(|error| failure("pull", None, error))?;
    }

    for run in runs.iter() {
        let spec = container_spec(run, plan);
        runtime
            .create_container(&spec)
            .await
            .map_err(|error| failure("create", Some(run.service.name.clone()), error))?;
        resources.containers.push(run.container.clone());
    }

    let app_container = runs[app_index].container.clone();
    runtime
        .start_container(&app_container)
        .await
        .map_err(|error| failure("start", Some(runs[app_index].service.name.clone()), error))?;
    inspect(runtime, &mut runs[app_index]).await?;

    if !cached {
        run_setup(runtime, config, plan, &mut runs[app_index], &plan.log_dir).await?;
    }

    for (index, run) in runs.iter_mut().enumerate() {
        if index == app_index {
            continue;
        }
        runtime
            .start_container(&run.container)
            .await
            .map_err(|error| failure("start", Some(run.service.name.clone()), error))?;
        inspect(runtime, run).await?;
    }

    Ok(())
}

/// Runs the Workspace setup command inside a started app container.
///
/// Shared by provisioning and `service_restart`: a restart that reruns setup
/// must reproduce provisioning's behavior exactly, from invalidating the
/// completion marker to recording it again after a clean exit.
pub(crate) async fn run_setup(
    runtime: &Runtime,
    config: &WorkspaceConfig,
    plan: &Plan,
    app: &mut ServiceRun,
    log_dir: &Path,
) -> Result<(), ProvisionFailure> {
    // A rerun must never begin with a completion marker on disk: if the check
    // before this call only reported a miss but the marker survived (a volume
    // vanished while removal failed, or a marker outlived a failed rerun), a
    // later Session could trust this key against partial cache state. Clear it
    // now and fail when it cannot be cleared.
    plan.cache.invalidate().map_err(|error| {
        failure(
            "cache",
            Some(app.service.name.clone()),
            RuntimeError::io("cache invalidate", error),
        )
    })?;

    let setup = &config.setup;
    match runtime
        .exec(
            &app.container,
            &setup.command,
            Some(&setup.working_dir),
            &BTreeMap::new(),
            SETUP_TIMEOUT,
        )
        .await
    {
        Ok(output) => {
            logs::append_setup(log_dir, &app.service.name, &output.stdout, &output.stderr);
            // A dead container reports its own failure through readiness as a
            // failed Service; only a setup command that exits nonzero while the
            // container still runs is a setup failure.
            if output.exit_code != 0 && !container_exited(runtime, &app.container).await {
                return Err(ProvisionFailure::Setup {
                    exit_code: output.exit_code,
                    stderr_tail: output.stderr,
                });
            }
            // Only a clean exit proves setup completed for this key. A marker
            // that cannot be written is only a safe rerun later, so it never
            // fails provisioning.
            if output.exit_code == 0
                && let Err(error) = plan.cache.record_complete()
            {
                tracing::warn!(%error, "could not record the setup-cache marker");
            }
        }
        Err(error) => {
            if !container_exited(runtime, &app.container).await {
                return Err(failure("setup", Some(app.service.name.clone()), error));
            }
        }
    }
    Ok(())
}

/// Reports whether a container has exited or reports an unknown status.
async fn container_exited(runtime: &Runtime, container: &str) -> bool {
    match runtime.inspect_container(container).await {
        Ok(state) => matches!(
            state.status,
            ContainerStatus::Exited | ContainerStatus::Unknown(_)
        ),
        Err(_) => false,
    }
}

/// Inspects a started container and records its published host ports.
async fn inspect(runtime: &Runtime, run: &mut ServiceRun) -> Result<(), ProvisionFailure> {
    let state = runtime
        .inspect_container(&run.container)
        .await
        .map_err(|error| failure("inspect", Some(run.service.name.clone()), error))?;
    run.host_ports = state.ports;
    Ok(())
}

/// Builds the labels shared by a Session's network and containers.
fn session_labels(plan: &Plan) -> Labels {
    let mut labels = Labels::new();
    labels.insert(SESSION_LABEL, plan.session_id.to_string());
    labels.insert(WORKSPACE_LABEL, plan.workspace.clone());
    labels
}

/// Builds the labels for a Workspace's cache volumes.
///
/// Cache volumes outlive Sessions, so they carry the workspace and cache key
/// but never a Session id.
pub(crate) fn cache_labels(plan: &Plan) -> Labels {
    let mut labels = Labels::new();
    labels.insert(WORKSPACE_LABEL, plan.cache.workspace().to_owned());
    labels.insert(CACHE_KEY_LABEL, plan.cache.key().to_owned());
    labels
}

/// Builds the create spec for one Service.
pub(crate) fn container_spec(run: &ServiceRun, plan: &Plan) -> ContainerSpec {
    let mut labels = Labels::new();
    labels.insert(SESSION_LABEL, plan.session_id.to_string());
    labels.insert(WORKSPACE_LABEL, plan.workspace.clone());
    labels.insert(SERVICE_LABEL, run.service.name.clone());
    labels.insert(ROLE_LABEL, role_label(run.role));

    let mounts = if run.role == WireRole::App {
        let mut mounts = vec![Mount::Bind {
            source: PathBuf::from(&plan.workspace),
            target: WORKSPACE_MOUNT.to_owned(),
        }];
        mounts.extend(plan.cache.volumes().iter().map(|volume| Mount::Volume {
            name: volume.name.clone(),
            target: volume.target.clone(),
        }));
        mounts
    } else {
        Vec::new()
    };

    ContainerSpec {
        name: run.container.clone(),
        image: service_image(&run.service),
        command: run.service.command.clone(),
        env: run.service.env.clone(),
        labels,
        network: Some(plan.network.clone()),
        ports: run.service.ports.clone(),
        mounts,
        workdir: None,
    }
}

/// Returns the wire role label value.
fn role_label(role: WireRole) -> &'static str {
    match role {
        WireRole::App => "app",
        WireRole::Backing => "backing",
    }
}

/// Returns the container port the readiness probe targets, when one exists.
fn readiness_port(service: &ServiceConfig) -> Option<u16> {
    service
        .readiness
        .as_ref()
        .and_then(|readiness| readiness.tcp_port)
        .or_else(|| service.ports.first().copied())
}

/// Wraps a runtime failure with the step and Service it belongs to.
pub(crate) fn failure(
    step: &'static str,
    service: Option<String>,
    error: RuntimeError,
) -> ProvisionFailure {
    ProvisionFailure::Provision {
        step,
        service,
        detail: error.to_string(),
    }
}
