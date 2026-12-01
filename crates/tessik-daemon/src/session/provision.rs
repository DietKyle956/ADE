//! Building a Session's Environment from a validated Workspace config.
//!
//! Provisioning creates the private network, one labelled cache volume per
//! configured cache directory, one labelled container per Service, starts the
//! app, runs setup inside it, and starts the remaining Services in declaration
//! order. Every resource is recorded on [`Resources`] as soon as it exists so
//! a later failure can tear down exactly what was created.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use tessik_protocol::ServiceRole as WireRole;
use tessik_protocol::{PROVISION_FAILED, SETUP_FAILED, ServiceState, ServiceStatus, SessionId};

use crate::config::{
    APP_IMAGE, ServiceConfig, ServiceRole as ConfigRole, WORKSPACE_MOUNT, WorkspaceConfig,
};
use crate::runtime::{
    ContainerSpec, ContainerStatus, Labels, Mount, ROLE_LABEL, Runtime, RuntimeError,
    SERVICE_LABEL, SESSION_LABEL, WORKSPACE_LABEL,
};

use super::logs;
use super::registry::Resources;

/// Deadline for the workspace setup command.
const SETUP_TIMEOUT: Duration = Duration::from_secs(600);

/// Names and paths a Session uses, computed before any runtime call.
#[derive(Debug)]
pub(crate) struct Plan {
    /// Session these names belong to.
    pub(crate) session_id: SessionId,
    /// Absolute Workspace path, as given and as mounted.
    pub(crate) workspace: String,
    /// Private runtime network name.
    pub(crate) network: String,
    /// Cache volumes with their container mount targets.
    pub(crate) volumes: Vec<PlannedVolume>,
    /// Directory holding captured Service logs.
    pub(crate) log_dir: PathBuf,
}

/// One cache volume and the container path it backs.
#[derive(Debug)]
pub(crate) struct PlannedVolume {
    /// Runtime volume name.
    pub(crate) name: String,
    /// Absolute container path the volume mounts at.
    pub(crate) target: String,
}

impl Plan {
    /// Computes every per-Session name without touching the runtime.
    pub(crate) fn new(
        session_id: SessionId,
        workspace: &str,
        config: &WorkspaceConfig,
        data_dir: &Path,
    ) -> Self {
        let id = session_id.to_string();
        let volumes = config
            .setup
            .cache_dirs
            .iter()
            .enumerate()
            .map(|(index, cache_dir)| PlannedVolume {
                name: format!("tessik-{id}-{}-{index}", slug(cache_dir)),
                target: cache_dir.clone(),
            })
            .collect();
        Self {
            session_id,
            workspace: workspace.to_owned(),
            network: format!("tessik-{id}"),
            volumes,
            log_dir: data_dir.join("sessions").join(&id).join("logs"),
        }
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
}

impl ServiceRun {
    /// Renders the Service status carried by a Session result.
    pub(crate) fn status(&self) -> ServiceStatus {
        let endpoint = self
            .readiness_port
            .and_then(|port| self.host_ports.get(&port).copied())
            .map(|host| format!("http://127.0.0.1:{host}"));
        ServiceStatus {
            name: self.service.name.clone(),
            role: self.role,
            state: if self.ready {
                ServiceState::Ready
            } else if self.failed {
                ServiceState::Failed
            } else {
                ServiceState::Starting
            },
            endpoint,
            restart_count: 0,
            last_error: if self.ready {
                None
            } else {
                self.last_error.clone()
            },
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

    for volume in &plan.volumes {
        runtime
            .create_volume(&volume.name, &labels)
            .await
            .map_err(|error| failure("volume", None, error))?;
        resources.volumes.push(volume.name.clone());
    }

    let mut images: Vec<String> = Vec::new();
    for run in runs.iter() {
        let image = image_for(run);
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

    let app_index = runs
        .iter()
        .position(|run| run.role == WireRole::App)
        .expect("validated config declares exactly one app service");
    let app_container = runs[app_index].container.clone();
    runtime
        .start_container(&app_container)
        .await
        .map_err(|error| failure("start", Some(runs[app_index].service.name.clone()), error))?;
    inspect(runtime, &mut runs[app_index]).await?;

    let setup = &config.setup;
    match runtime
        .exec(
            &app_container,
            &setup.command,
            Some(&setup.working_dir),
            &BTreeMap::new(),
            SETUP_TIMEOUT,
        )
        .await
    {
        Ok(output) => {
            logs::append_setup(
                &plan.log_dir,
                &runs[app_index].service.name,
                &output.stdout,
                &output.stderr,
            );
            // A dead container reports its own failure through readiness as a
            // failed Service; only a setup command that exits nonzero while
            // the container still runs is a setup failure.
            if output.exit_code != 0 && !container_exited(runtime, &app_container).await {
                return Err(ProvisionFailure::Setup {
                    exit_code: output.exit_code,
                    stderr_tail: output.stderr,
                });
            }
        }
        Err(error) => {
            if !container_exited(runtime, &app_container).await {
                return Err(failure(
                    "setup",
                    Some(runs[app_index].service.name.clone()),
                    error,
                ));
            }
        }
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

/// Builds the labels shared by a Session's network and volumes.
fn session_labels(plan: &Plan) -> Labels {
    let mut labels = Labels::new();
    labels.insert(SESSION_LABEL, plan.session_id.to_string());
    labels.insert(WORKSPACE_LABEL, plan.workspace.clone());
    labels
}

/// Builds the create spec for one Service.
fn container_spec(run: &ServiceRun, plan: &Plan) -> ContainerSpec {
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
        mounts.extend(plan.volumes.iter().map(|volume| Mount::Volume {
            name: volume.name.clone(),
            target: volume.target.clone(),
        }));
        mounts
    } else {
        Vec::new()
    };

    ContainerSpec {
        name: run.container.clone(),
        image: image_for(run),
        command: run.service.command.clone(),
        env: run.service.env.clone(),
        labels,
        network: Some(plan.network.clone()),
        ports: run.service.ports.clone(),
        mounts,
        workdir: None,
    }
}

/// Returns the Service image, defaulting the app to [`APP_IMAGE`].
fn image_for(run: &ServiceRun) -> String {
    run.service
        .image
        .clone()
        .unwrap_or_else(|| APP_IMAGE.to_owned())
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

/// Turns a cache directory into a volume-name-safe slug.
///
/// The final path component is lowercased; anything outside ASCII
/// alphanumerics and underscores becomes a dash, and leading or trailing
/// dashes are trimmed. The cache index keeps names unique regardless.
fn slug(cache_dir: &str) -> String {
    let component = Path::new(cache_dir)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("cache");
    let mut slug: String = component
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' {
                character.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    while slug.contains("--") {
        slug = slug.replace("--", "-");
    }
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        "cache".to_owned()
    } else {
        slug.to_owned()
    }
}

/// Wraps a runtime failure with the step and Service it belongs to.
fn failure(step: &'static str, service: Option<String>, error: RuntimeError) -> ProvisionFailure {
    ProvisionFailure::Provision {
        step,
        service,
        detail: error.to_string(),
    }
}
