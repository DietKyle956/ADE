//! Session lifecycle: provisioning, readiness, log capture, health
//! supervision, and teardown.
//!
//! A [`Sessions`] value owns the in-memory registry of live Sessions and the
//! [`RuntimeHandle`] every Session provisions through. `create` validates the
//! Workspace configuration before touching a container runtime, registers the
//! Session first so a concurrent `end` can always find it, builds the
//! Environment, waits for readiness, captures each Service's logs, and starts
//! one background supervisor per Service that is not already failed. `end`
//! stops those supervisors, removes the Environment best-effort, and leaves
//! the recorded logs on disk. `exec` runs one command in a live Session's app
//! container and reports its bounded output. `restart` recreates one named
//! Service, rerunning setup only when the app Service's cache key changed, and
//! waits for it under the Session readiness deadline.
//!
//! The registry lock is a synchronous mutex and is never held across an
//! `.await`; each Session carries its own asynchronous lifecycle lock, which
//! serializes provisioning against teardown.

mod cache;
mod exec;
mod logs;
mod provision;
mod readiness;
mod registry;
mod restart;
// ADE-31 stores the Session's published records in the Roster and seeds them
// from `create`; ADE-32 publishes supervision transitions through it, and
// ADE-33 reseeds and publishes restart through it. The remaining dead
// operations are `close`, which ADE-34 moves `end` onto, and `state`, which
// the future `session.get` read path uses. Remove this allow when the last
// caller lands.
#[allow(dead_code)]
mod roster;
mod supervision;
mod teardown;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tessik_protocol::{
    INVALID_CONFIG, Outcome, RUNTIME_UNAVAILABLE, ServiceState, ServiceStatus, SessionCreateParams,
    SessionData, SessionEndParams, SessionId, SessionState, ToolError, UNKNOWN_SESSION,
};

use crate::config::{ServiceRole, load_workspace_config};
use crate::runtime::{RuntimeError, RuntimeHandle};

use provision::Plan;
use registry::{Entry, ExecTarget, Phase, Registry};
use supervision::SupervisionSettings;

/// Environment variable overriding the readiness deadline, in milliseconds.
pub const READINESS_TIMEOUT_ENV: &str = "TESSIK_READINESS_TIMEOUT_MS";

/// Readiness deadline used when [`READINESS_TIMEOUT_ENV`] is unset or invalid.
pub const DEFAULT_READINESS_TIMEOUT: Duration = Duration::from_secs(180);

/// Handle to the daemon's Session lifecycle operations.
///
/// Cloning shares one registry, so every clone sees the same live Sessions.
#[derive(Debug, Clone)]
pub struct Sessions {
    inner: Arc<Inner>,
}

/// Process-lifetime state shared by every [`Sessions`] clone.
#[derive(Debug)]
struct Inner {
    runtime: RuntimeHandle,
    data_dir: PathBuf,
    readiness_timeout: Duration,
    supervision: SupervisionSettings,
    registry: Registry,
    /// Per-setup-cache-key provisioning locks.
    ///
    /// Sessions whose plans resolve to the same [`cache::SetupCache`] key
    /// share cache volumes, so their provisioning is serialized: setup never
    /// mutates a shared cache volume concurrently. One entry per distinct key,
    /// kept for the process lifetime.
    cache_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl Inner {
    /// Returns the provisioning lock for one setup-cache key.
    ///
    /// The returned [`Arc`] is shared, so callers that hold it across an
    /// `.await` do not touch the synchronous map lock.
    fn cache_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.cache_locks.lock().expect("cache lock map poisoned");
        Arc::clone(
            locks
                .entry(key.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }
}

impl Sessions {
    /// Creates a Session manager, reading the environment overrides once.
    ///
    /// An unset, blank, or unparsable [`READINESS_TIMEOUT_ENV`] falls back to
    /// [`DEFAULT_READINESS_TIMEOUT`]; the supervision settings come from their
    /// own environment variables, with their documented defaults.
    pub fn new(runtime: RuntimeHandle, data_dir: PathBuf) -> Self {
        let timeout = std::env::var(READINESS_TIMEOUT_ENV)
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_READINESS_TIMEOUT);
        Self::with_supervision_settings(runtime, data_dir, timeout, SupervisionSettings::from_env())
    }

    /// Creates a Session manager with an explicit readiness deadline.
    ///
    /// Supervision uses its default settings; tests rely on this constructor.
    pub fn with_readiness_timeout(
        runtime: RuntimeHandle,
        data_dir: PathBuf,
        readiness_timeout: Duration,
    ) -> Self {
        Self::with_supervision_settings(
            runtime,
            data_dir,
            readiness_timeout,
            SupervisionSettings::default(),
        )
    }

    /// Creates a Session manager with explicit readiness and supervision settings.
    pub(crate) fn with_supervision_settings(
        runtime: RuntimeHandle,
        data_dir: PathBuf,
        readiness_timeout: Duration,
        supervision: SupervisionSettings,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                runtime,
                data_dir,
                readiness_timeout,
                supervision,
                registry: Registry::new(),
                cache_locks: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Validates a Workspace and provisions one Session's Environment.
    ///
    /// The configuration is loaded and validated first, so an invalid
    /// Workspace returns [`INVALID_CONFIG`] without invoking the runtime. The
    /// Session is registered before provisioning, so a concurrent `end` can
    /// always find it; a failed provision tears down what it created and
    /// drops the registry entry again.
    ///
    /// Provisioning is serialized per setup-cache key: Sessions resolving to
    /// the same key (same workspace and setup inputs) share cache volumes, so
    /// each waits for the previous one to finish before touching them.
    pub async fn create(&self, params: &SessionCreateParams) -> Outcome<SessionData> {
        let config = match load_workspace_config(Path::new(&params.workspace)) {
            Ok(config) => config,
            Err(error) => {
                return Outcome::error(ToolError::with_data(
                    INVALID_CONFIG,
                    error.to_string(),
                    error.data(),
                ));
            }
        };

        let session_id = SessionId::new();
        let plan = match Plan::new(session_id, &params.workspace, &config, &self.inner.data_dir) {
            Ok(plan) => plan,
            Err(error) => {
                return Outcome::error(ToolError::with_data(
                    INVALID_CONFIG,
                    error.to_string(),
                    error.data(),
                ));
            }
        };
        // Serialize provisioning for Sessions resolving to the same setup-cache
        // key (same canonical workspace and setup inputs): they share cache
        // volumes, so setup must never mutate one concurrently. The guard is
        // held until `create` returns, so a concurrent Session either sees the
        // completed marker and skips setup or reruns it against a settled cache.
        let cache_lock = self.inner.cache_lock(plan.cache.key());
        let _cache_guard = cache_lock.lock_owned().await;

        // Validation guarantees exactly one app Service, so `exec` always has
        // a single target container. Its working directory defaults to the
        // setup working directory, which validation keeps inside /workspace.
        let app = config
            .services
            .iter()
            .find(|service| service.role == ServiceRole::App)
            .expect("validated config declares exactly one app service");
        let entry = Arc::new(Entry::new(
            params.workspace.clone(),
            params.name.clone(),
            ExecTarget {
                container: plan.container(&app.name),
                working_dir: config.setup.working_dir.clone(),
            },
            config.clone(),
            plan.clone(),
        ));
        // Take the lifecycle lock before publishing the entry, so a concurrent
        // `end` cannot tear down a half-built Environment.
        let mut state = entry.lock().await;
        self.inner.registry.insert(session_id, Arc::clone(&entry));

        let runtime = match self.inner.runtime.get().await {
            Ok(runtime) => runtime,
            Err(error) => {
                state.phase = Phase::Failed;
                entry.mark_ended();
                drop(state);
                self.inner.registry.remove(&session_id);
                return Outcome::error(runtime_unavailable(error));
            }
        };

        let mut runs = plan.services(&config);
        match provision::provision(&runtime, &config, &plan, &mut state.resources, &mut runs).await
        {
            Ok(()) => {
                readiness::wait_until_ready(&mut runs, self.inner.readiness_timeout).await;
                readiness::report_exited(&runtime, &mut runs).await;
                for run in &mut runs {
                    let captured = logs::capture(
                        &runtime,
                        &run.container,
                        &plan.log_dir,
                        &run.service.name,
                        &mut run.log_seen,
                    )
                    .await;
                    run.log_tail = logs::tail(&captured);
                }

                state.roster.seed(&runs);
                let snapshot = state.roster.snapshot();
                let ready = snapshot.state == SessionState::Ready;
                let data = SessionData {
                    session_id,
                    workspace: Some(params.workspace.clone()),
                    name: params.name.clone(),
                    state: snapshot.state,
                    services: snapshot.services,
                };
                state.phase = Phase::Live;
                drop(state);

                let supervisors = supervision::spawn(
                    Arc::clone(&runtime),
                    Arc::clone(&entry),
                    runs,
                    plan.log_dir.clone(),
                    self.inner.supervision,
                    self.inner.readiness_timeout,
                );
                entry.set_supervisors(supervisors);

                if ready {
                    Outcome::ok(data)
                } else {
                    Outcome::degraded(data)
                }
            }
            Err(failure) => {
                teardown::teardown(&runtime, &mut state.resources).await;
                state.phase = Phase::Failed;
                entry.mark_ended();
                drop(state);
                self.inner.registry.remove(&session_id);
                Outcome::error(ToolError::with_data(
                    failure.code(),
                    failure.message(),
                    failure.data(session_id),
                ))
            }
        }
    }

    /// Ends a Session and removes its Environment best-effort.
    ///
    /// An unknown or already-failed Session id answers `ok` with an ended
    /// result carrying no Workspace. Repeated `end` calls answer the same
    /// ended result: a Service the supervisor already marked failed stays
    /// failed, and every other Service is reported as `Exited`. Failures while
    /// removing resources never fail the call.
    pub async fn end(&self, params: &SessionEndParams) -> Outcome<SessionData> {
        let session_id = params.session_id;
        let Some(entry) = self.inner.registry.get(&session_id) else {
            return Outcome::ok(unknown_ended(session_id));
        };

        // Stop health supervision before touching any container, so no
        // supervisor can observe or fight the teardown. A repeated `end`
        // finds no tasks left.
        entry.abort_supervisors();
        let mut state = entry.lock().await;
        match state.phase {
            Phase::Failed => Outcome::ok(unknown_ended(session_id)),
            Phase::Ended => Outcome::ok(ended_data(
                session_id,
                Some(entry.workspace.clone()),
                entry.name.clone(),
                state.published_services(),
            )),
            Phase::Provisioning | Phase::Live => {
                // Mark ended and abort again under the lifecycle lock: `create`
                // publishes its statuses, drops the guard, and only then
                // installs supervisors, so an `end` that raced the first abort
                // must not let newly installed tasks observe a teardown.
                entry.mark_ended();
                entry.abort_supervisors();
                if let Ok(runtime) = self.inner.runtime.get().await {
                    teardown::teardown(&runtime, &mut state.resources).await;
                }
                state.phase = Phase::Ended;
                let services = exited(&state.published_services());
                for service in &services {
                    state.replace_published(service.clone());
                }
                Outcome::ok(ended_data(
                    session_id,
                    Some(entry.workspace.clone()),
                    entry.name.clone(),
                    services,
                ))
            }
        }
    }

    /// Reports whether `id` names a Session that has not ended.
    pub fn exists(&self, id: &SessionId) -> bool {
        self.inner.registry.exists(id)
    }
}

/// Builds the `unknown_session` Tool error for an id the daemon has not
/// registered or has already torn down.
pub(crate) fn unknown_session(session_id: SessionId) -> ToolError {
    ToolError::with_data(
        UNKNOWN_SESSION,
        format!("unknown session: {session_id}"),
        json!({ "session_id": session_id.to_string() }),
    )
}

/// Maps a runtime detection failure onto the `runtime_unavailable` Tool error.
fn runtime_unavailable(error: RuntimeError) -> ToolError {
    match error {
        RuntimeError::Unavailable { candidates, remedy } => {
            let message = format!("no usable container runtime among {candidates:?}: {remedy}");
            ToolError::with_data(
                RUNTIME_UNAVAILABLE,
                message,
                json!({"candidates": candidates, "remedy": remedy}),
            )
        }
        other => {
            let detail = other.to_string();
            ToolError::with_data(
                RUNTIME_UNAVAILABLE,
                detail.clone(),
                json!({"detail": detail}),
            )
        }
    }
}

/// Builds the ended result for an unknown or failed Session.
fn unknown_ended(session_id: SessionId) -> SessionData {
    ended_data(session_id, None, None, Vec::new())
}

/// Builds an ended result with the given Workspace, label, and Services.
fn ended_data(
    session_id: SessionId,
    workspace: Option<String>,
    name: Option<String>,
    services: Vec<ServiceStatus>,
) -> SessionData {
    SessionData {
        session_id,
        workspace,
        name,
        state: SessionState::Ended,
        services,
    }
}

/// Returns copies of `services` with every Service reported as exited.
///
/// A Service the supervisor already marked failed stays failed: its exit was
/// the reason it will never run again, and `end` reports the latest status.
fn exited(services: &[ServiceStatus]) -> Vec<ServiceStatus> {
    services
        .iter()
        .cloned()
        .map(|mut service| {
            if service.state != ServiceState::Failed {
                service.state = ServiceState::Exited;
            }
            service
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::Path;
    use std::time::Duration;

    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tessik_protocol::{
        INVALID_CONFIG, Outcome, PROVISION_FAILED, SETUP_FAILED, ServiceState, SessionCreateParams,
        SessionData, SessionEndParams, SessionId, SessionState,
    };
    use tessik_testkit::FakeRuntime;

    use crate::config::APP_IMAGE;
    use crate::runtime::{DetectionConfig, RuntimeHandle};

    use super::Sessions;

    /// A valid Workspace with one app Service, one backing Service, and a cache.
    const CONFIG: &str = r#"
app_url = "http://127.0.0.1:3000"

[setup]
command = ["npm", "install"]
working_dir = "/workspace"
lockfiles = ["package-lock.json"]
cache_dirs = ["/workspace/node_modules"]

[[services]]
name = "web"
role = "app"
command = ["npm", "run", "dev"]
ports = [3000]

[[services]]
name = "db"
role = "backing"
image = "docker.io/library/postgres:16"
command = ["postgres"]
ports = [5432]
readiness = { tcp_port = 5432 }
"#;

    /// A fake runtime, its detection handle, and the two temporary roots.
    struct Harness {
        fake: FakeRuntime,
        handle: Option<RuntimeHandle>,
        workspace: TempDir,
        data: TempDir,
    }

    impl Harness {
        fn new() -> Self {
            let fake = FakeRuntime::new().expect("fake runtime");
            let binary = fake.install("podman").expect("install fake runtime");
            let handle = RuntimeHandle::new(DetectionConfig {
                override_binary: Some(binary),
                search_path: None,
                command_deadline: Duration::from_secs(10),
                extra_env: fake.env(),
            });
            Self {
                fake,
                handle: Some(handle),
                workspace: TempDir::new().expect("workspace"),
                data: TempDir::new().expect("data"),
            }
        }

        /// Detects the fake runtime once, clears the detection trace, and
        /// builds a Session manager over it.
        async fn sessions(&mut self, timeout: Duration) -> Sessions {
            let handle = self.handle.take().expect("runtime handle");
            // Parallel tests spawn many fake-runtime children at once, so a
            // single spawn can fail transiently (for example when the host is
            // out of processes) even though the fake binary is known good.
            // Retry detection a bounded number of times instead of turning
            // that transient failure into a missing-runtime result.
            let mut attempts = 0;
            loop {
                match handle.get().await {
                    Ok(_) => break,
                    Err(error) if attempts == 4 => panic!("fake runtime detects: {error:?}"),
                    Err(_) => {
                        attempts += 1;
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
            self.fake.clear_trace().expect("clear trace");
            Sessions::with_readiness_timeout(handle, self.data.path().to_path_buf(), timeout)
        }

        /// Writes [`CONFIG`] into a fresh Workspace and returns its path.
        fn write_config(&self) -> String {
            let path = self.workspace.path().join("tessik.toml");
            fs::write(&path, CONFIG).expect("write config");
            self.workspace.path().display().to_string()
        }

        /// Returns the absolute Workspace path, with no configuration file.
        fn empty_workspace(&self) -> String {
            self.workspace.path().display().to_string()
        }

        /// Returns the absolute path of a Workspace that does not exist.
        fn missing_workspace(&self) -> String {
            self.workspace.path().join("missing").display().to_string()
        }
    }

    /// Collects every traced invocation's argv.
    fn invocations(fake: &FakeRuntime) -> Vec<Vec<String>> {
        fake.invocations()
            .expect("read trace")
            .into_iter()
            .map(|invocation| invocation.argv)
            .collect()
    }

    /// Reports whether `expected` appears verbatim in `invocations`.
    fn contains(invocations: &[Vec<String>], expected: &[String]) -> bool {
        invocations.iter().any(|argv| argv == expected)
    }

    /// Returns the index of the first verbatim `expected` invocation.
    fn position(invocations: &[Vec<String>], expected: &[String]) -> Option<usize> {
        invocations.iter().position(|argv| argv == expected)
    }

    /// Renders the sorted `--label key=value` pairs the driver emits.
    fn label_args(pairs: &[(&str, String)]) -> Vec<String> {
        let mut labels: BTreeMap<&str, String> = pairs
            .iter()
            .map(|(key, value)| (*key, value.clone()))
            .collect();
        labels.insert("dev.tessik.managed", "true".to_owned());
        let mut args = Vec::new();
        for (key, value) in labels {
            args.push("--label".to_owned());
            args.push(format!("{key}={value}"));
        }
        args
    }

    /// Creates a Session and returns its data, panicking on an error envelope.
    async fn create(sessions: &Sessions, workspace: &str, name: Option<&str>) -> SessionData {
        let params = SessionCreateParams {
            workspace: workspace.to_owned(),
            name: name.map(str::to_owned),
        };
        match sessions.create(&params).await {
            Outcome::Ok { data } | Outcome::Degraded { data } => data,
            Outcome::Error { error } => panic!("session create failed: {error:?}"),
        }
    }

    /// Reads a fake runtime state document, treating absence as an empty map.
    fn state_document(fake: &FakeRuntime, name: &str) -> Value {
        let path = fake.state_dir().join(name);
        match fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).expect("state document is JSON"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
            Err(error) => panic!("read {}: {error}", path.display()),
        }
    }

    /// Reads one `--label key=value` value from a traced argv.
    fn label_value<'a>(argv: &'a [String], key: &str) -> Option<&'a str> {
        let mut index = 0;
        while index + 1 < argv.len() {
            if argv[index] == "--label"
                && let Some((name, value)) = argv[index + 1].split_once('=')
                && name == key
            {
                return Some(value);
            }
            index += 1;
        }
        None
    }

    /// Reports whether `argv` is a traced setup `exec` of the fixture command.
    fn is_setup_exec(argv: &[String]) -> bool {
        argv.first().is_some_and(|word| word == "exec")
            && argv.ends_with(&["npm".to_owned(), "install".to_owned()])
    }

    /// Returns the cache volume names created by traced invocations.
    fn created_volumes(invocations: &[Vec<String>]) -> Vec<String> {
        invocations
            .iter()
            .filter(|argv| argv.len() >= 3 && argv[0] == "volume" && argv[1] == "create")
            .filter_map(|argv| argv.last().cloned())
            .collect()
    }

    /// Returns the setup completion markers under the data root.
    fn markers(data: &Path) -> Vec<String> {
        let directory = data.join("setup-cache");
        let Ok(entries) = fs::read_dir(&directory) else {
            return Vec::new();
        };
        entries
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".complete"))
            .collect()
    }

    /// Asserts no Session-scoped resource remains, and that the Workspace's
    /// cache volumes persist with workspace and cache-key labels but no
    /// Session label.
    fn assert_no_containers_or_networks(fake: &FakeRuntime, workspace: &Path) {
        assert_eq!(state_document(fake, "networks.json"), json!({}));
        let directory = fake.state_dir().join("containers");
        if let Ok(entries) = fs::read_dir(&directory) {
            let leftovers: Vec<String> = entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect();
            assert!(
                leftovers.is_empty(),
                "containers left behind: {leftovers:?}"
            );
        }

        let volumes = state_document(fake, "volumes.json");
        let volumes = volumes
            .as_object()
            .expect("volumes.json should hold an object");
        assert!(!volumes.is_empty(), "cache volumes should survive");
        let canonical = fs::canonicalize(workspace).expect("canonicalize workspace");
        let canonical = canonical.to_string_lossy();
        for (name, record) in volumes {
            let labels = record
                .get("labels")
                .and_then(Value::as_object)
                .unwrap_or_else(|| panic!("volume {name} should carry labels"));
            assert_eq!(
                labels.get("dev.tessik.workspace").and_then(Value::as_str),
                Some(canonical.as_ref()),
                "volume {name} should be workspace-scoped"
            );
            assert!(
                labels
                    .get("dev.tessik.cache-key")
                    .and_then(Value::as_str)
                    .is_some_and(|key| key.len() == 64),
                "volume {name} should name its cache-key digest"
            );
            assert!(
                !labels.contains_key("dev.tessik.session"),
                "volume {name} must not be Session-scoped"
            );
        }
    }

    /// Returns the Session log directory under the data root.
    fn log_dir(data: &Path, id: SessionId) -> std::path::PathBuf {
        data.join("sessions").join(id.to_string()).join("logs")
    }

    #[tokio::test]
    async fn create_provisions_isolated_environment_and_reports_ready() {
        let mut harness = Harness::new();
        harness
            .fake
            .scenario(json!({
                "log_lines": {
                    "web": ["listening on 3000"],
                    "db": ["database ready"],
                },
            }))
            .expect("scenario");
        let workspace = harness.write_config();
        let sessions = harness.sessions(Duration::from_millis(1500)).await;

        let data = create(&sessions, &workspace, Some("demo")).await;
        let id = data.session_id;

        assert_eq!(data.workspace.as_deref(), Some(workspace.as_str()));
        assert_eq!(data.name.as_deref(), Some("demo"));
        assert_eq!(data.state, SessionState::Ready);
        assert_eq!(data.services.len(), 2);
        assert!(sessions.exists(&id));

        let web = &data.services[0];
        assert_eq!(web.name, "web");
        assert_eq!(web.role, tessik_protocol::ServiceRole::App);
        assert_eq!(web.state, ServiceState::Ready);
        let web_host = harness
            .fake
            .container_port(&format!("tessik-{id}-web"), 3000)
            .expect("web host port");
        assert_eq!(
            web.endpoint.as_deref(),
            Some(format!("http://127.0.0.1:{web_host}").as_str())
        );
        assert!(web.log_tail.contains("listening on 3000"));

        let db = &data.services[1];
        assert_eq!(db.name, "db");
        assert_eq!(db.role, tessik_protocol::ServiceRole::Backing);
        assert_eq!(db.state, ServiceState::Ready);
        let db_host = harness
            .fake
            .container_port(&format!("tessik-{id}-db"), 5432)
            .expect("db host port");
        assert_eq!(
            db.endpoint.as_deref(),
            Some(format!("http://127.0.0.1:{db_host}").as_str())
        );

        let logs = log_dir(harness.data.path(), id);
        assert!(
            fs::read_to_string(logs.join("web.log"))
                .expect("web log")
                .contains("listening on 3000")
        );
        assert!(
            fs::read_to_string(logs.join("db.log"))
                .expect("db log")
                .contains("database ready")
        );

        let invocations = invocations(&harness.fake);

        let mut network = vec!["network".to_owned(), "create".to_owned()];
        network.extend(label_args(&[
            ("dev.tessik.session", id.to_string()),
            ("dev.tessik.workspace", workspace.clone()),
        ]));
        network.push(format!("tessik-{id}"));
        assert!(contains(&invocations, &network), "network create argv");

        let canonical = fs::canonicalize(harness.workspace.path())
            .expect("canonicalize workspace")
            .to_string_lossy()
            .into_owned();
        let volume_create = invocations
            .iter()
            .find(|argv| argv.len() >= 2 && argv[0] == "volume" && argv[1] == "create")
            .expect("volume create invocation");
        let volume_name = volume_create.last().expect("volume name").clone();
        let cache_key = label_value(volume_create, "dev.tessik.cache-key")
            .expect("volume create should carry the cache key")
            .to_owned();
        assert_eq!(
            label_value(volume_create, "dev.tessik.workspace"),
            Some(canonical.as_str()),
            "cache volumes are labelled with the canonical workspace"
        );
        assert_eq!(
            label_value(volume_create, "dev.tessik.session"),
            None,
            "cache volumes are workspace-scoped, not Session-scoped"
        );

        let mut volume = vec!["volume".to_owned(), "create".to_owned()];
        volume.extend(label_args(&[
            ("dev.tessik.workspace", canonical.clone()),
            ("dev.tessik.cache-key", cache_key),
        ]));
        volume.push(volume_name.clone());
        assert!(contains(&invocations, &volume), "volume create argv");

        let digest = volume_name
            .strip_prefix("tessik-cache-")
            .and_then(|rest| rest.strip_suffix("-0-node_modules"))
            .expect("cache volume should name its key and cache directory");
        assert_eq!(digest.len(), 64, "cache key is a 64-character digest");
        assert!(
            digest.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "cache volume name embeds a hex digest: {digest:?}"
        );

        assert!(contains(
            &invocations,
            &["pull".to_owned(), APP_IMAGE.to_owned()]
        ));
        assert!(contains(
            &invocations,
            &[
                "pull".to_owned(),
                "docker.io/library/postgres:16".to_owned()
            ]
        ));

        let mut web_create = vec![
            "create".to_owned(),
            "--name".to_owned(),
            format!("tessik-{id}-web"),
        ];
        web_create.extend(label_args(&[
            ("dev.tessik.role", "app".to_owned()),
            ("dev.tessik.service", "web".to_owned()),
            ("dev.tessik.session", id.to_string()),
            ("dev.tessik.workspace", workspace.clone()),
        ]));
        web_create.extend(["--network".to_owned(), format!("tessik-{id}")]);
        web_create.extend(["-p".to_owned(), "127.0.0.1::3000".to_owned()]);
        web_create.extend(["-v".to_owned(), format!("{workspace}:/workspace")]);
        web_create.extend([
            "-v".to_owned(),
            format!("{volume_name}:/workspace/node_modules"),
        ]);
        web_create.extend([
            APP_IMAGE.to_owned(),
            "npm".to_owned(),
            "run".to_owned(),
            "dev".to_owned(),
        ]);
        assert!(contains(&invocations, &web_create), "web create argv");

        let mut db_create = vec![
            "create".to_owned(),
            "--name".to_owned(),
            format!("tessik-{id}-db"),
        ];
        db_create.extend(label_args(&[
            ("dev.tessik.role", "backing".to_owned()),
            ("dev.tessik.service", "db".to_owned()),
            ("dev.tessik.session", id.to_string()),
            ("dev.tessik.workspace", workspace.clone()),
        ]));
        db_create.extend(["--network".to_owned(), format!("tessik-{id}")]);
        db_create.extend(["-p".to_owned(), "127.0.0.1::5432".to_owned()]);
        db_create.extend([
            "docker.io/library/postgres:16".to_owned(),
            "postgres".to_owned(),
        ]);
        assert!(contains(&invocations, &db_create), "db create argv");

        let start_web = vec!["start".to_owned(), format!("tessik-{id}-web")];
        let setup = vec![
            "exec".to_owned(),
            "-w".to_owned(),
            "/workspace".to_owned(),
            format!("tessik-{id}-web"),
            "npm".to_owned(),
            "install".to_owned(),
        ];
        let start_db = vec!["start".to_owned(), format!("tessik-{id}-db")];
        let start_web = position(&invocations, &start_web).expect("start web");
        let setup = position(&invocations, &setup).expect("setup exec");
        let start_db = position(&invocations, &start_db).expect("start db");
        assert!(
            start_web < setup && setup < start_db,
            "app starts, setup runs, then backing services start"
        );
    }

    #[tokio::test]
    async fn invalid_configurations_make_no_runtime_calls() {
        let mut harness = Harness::new();
        let empty = harness.empty_workspace();
        let missing = harness.missing_workspace();
        let sessions = harness.sessions(Duration::from_millis(500)).await;

        for workspace in ["relative/workspace".to_owned(), empty, missing] {
            let outcome = sessions
                .create(&SessionCreateParams {
                    workspace,
                    name: None,
                })
                .await;
            match outcome {
                Outcome::Error { error } => {
                    assert_eq!(error.code, INVALID_CONFIG);
                    assert!(error.data.is_some());
                }
                other => panic!("expected invalid config, got {other:?}"),
            }
        }

        assert!(invocations(&harness.fake).is_empty());
    }

    #[tokio::test]
    async fn setup_failure_reports_failure_and_keeps_cache_volumes() {
        let mut harness = Harness::new();
        let workspace = harness.write_config();
        harness
            .fake
            .scenario(json!({
                "exec_failures": [{
                    "match": ["npm", "install"],
                    "exit_code": 2,
                    "stdout": "installing",
                    "stderr": "boom",
                }],
            }))
            .expect("scenario");
        let sessions = harness.sessions(Duration::from_millis(500)).await;

        let outcome = sessions
            .create(&SessionCreateParams {
                workspace,
                name: None,
            })
            .await;
        let error = match outcome {
            Outcome::Error { error } => error,
            other => panic!("expected setup failure, got {other:?}"),
        };
        assert_eq!(error.code, SETUP_FAILED);
        let data = error.data.expect("setup failure data");
        let id: SessionId = data["session_id"]
            .as_str()
            .expect("session id")
            .parse()
            .expect("parse session id");
        assert_eq!(data["exit_code"], 2);
        assert_eq!(data["stderr_tail"], "boom");
        assert!(!sessions.exists(&id));

        assert_no_containers_or_networks(&harness.fake, harness.workspace.path());
        assert!(
            markers(harness.data.path()).is_empty(),
            "a failed setup must record no completion marker"
        );

        let log = fs::read_to_string(log_dir(harness.data.path(), id).join("web.log"))
            .expect("setup log");
        assert!(log.contains("installing"));
        assert!(log.contains("boom"));

        let invocations = invocations(&harness.fake);
        assert!(contains(
            &invocations,
            &["rm".to_owned(), "-f".to_owned(), format!("tessik-{id}-web")]
        ));
        assert!(contains(
            &invocations,
            &["rm".to_owned(), "-f".to_owned(), format!("tessik-{id}-db")]
        ));
        assert!(contains(
            &invocations,
            &[
                "network".to_owned(),
                "rm".to_owned(),
                format!("tessik-{id}")
            ]
        ));
        assert!(
            !invocations
                .iter()
                .any(|argv| argv.len() >= 2 && argv[0] == "volume" && argv[1] == "rm"),
            "cache volumes must outlive the Session: {invocations:?}"
        );
    }

    #[tokio::test]
    async fn never_ready_service_degrades_and_keeps_environment() {
        let mut harness = Harness::new();
        let workspace = harness.write_config();
        harness
            .fake
            .scenario(json!({"never_ready": ["web"]}))
            .expect("scenario");
        let sessions = harness.sessions(Duration::from_millis(500)).await;

        let data = match sessions
            .create(&SessionCreateParams {
                workspace,
                name: None,
            })
            .await
        {
            Outcome::Degraded { data } => data,
            other => panic!("expected degraded session, got {other:?}"),
        };
        let id = data.session_id;
        assert_eq!(data.state, SessionState::Degraded);

        let web = &data.services[0];
        assert_eq!(web.state, ServiceState::Starting);
        assert!(web.last_error.is_some());
        assert!(web.endpoint.is_none());
        assert_eq!(data.services[1].state, ServiceState::Ready);
        assert!(sessions.exists(&id));

        // The environment is kept until `end`.
        assert!(
            harness
                .fake
                .state_dir()
                .join("containers")
                .join(format!("tessik-{id}-web.json"))
                .exists()
        );
        assert!(
            state_document(&harness.fake, "networks.json")
                .get(format!("tessik-{id}"))
                .is_some()
        );

        let ended = match sessions.end(&SessionEndParams { session_id: id }).await {
            Outcome::Ok { data } => data,
            other => panic!("expected ended session, got {other:?}"),
        };
        assert_eq!(ended.state, SessionState::Ended);
        assert!(
            ended
                .services
                .iter()
                .all(|service| service.state == ServiceState::Exited)
        );
        assert_no_containers_or_networks(&harness.fake, harness.workspace.path());
    }

    #[tokio::test]
    async fn crashed_service_is_reported_as_failed() {
        let mut harness = Harness::new();
        let workspace = harness.write_config();
        harness
            .fake
            .scenario(json!({"crash_on_start": ["web"]}))
            .expect("scenario");
        let sessions = harness.sessions(Duration::from_millis(500)).await;

        let data = match sessions
            .create(&SessionCreateParams {
                workspace,
                name: None,
            })
            .await
        {
            Outcome::Degraded { data } => data,
            other => panic!("expected degraded session, got {other:?}"),
        };
        let id = data.session_id;
        assert_eq!(data.state, SessionState::Degraded);

        let web = &data.services[0];
        assert_eq!(web.state, ServiceState::Failed);
        let error = web.last_error.as_deref().expect("failed Service error");
        assert!(
            error.contains("container exited with code 1"),
            "last_error names the exit code: {error}"
        );

        let _ = sessions.end(&SessionEndParams { session_id: id }).await;
    }

    #[tokio::test]
    async fn end_is_idempotent_and_unknown_ids_end_cleanly() {
        let mut harness = Harness::new();
        let workspace = harness.write_config();
        let sessions = harness.sessions(Duration::from_millis(1500)).await;

        let data = create(&sessions, &workspace, Some("demo")).await;
        let id = data.session_id;

        let first = match sessions.end(&SessionEndParams { session_id: id }).await {
            Outcome::Ok { data } => data,
            other => panic!("expected ended session, got {other:?}"),
        };
        assert_eq!(first.state, SessionState::Ended);
        assert_eq!(first.workspace.as_deref(), Some(workspace.as_str()));
        assert_eq!(first.name.as_deref(), Some("demo"));
        assert!(
            first
                .services
                .iter()
                .all(|service| service.state == ServiceState::Exited)
        );
        let names: Vec<&str> = first
            .services
            .iter()
            .map(|service| service.name.as_str())
            .collect();
        assert_eq!(names, ["web", "db"]);
        assert!(!sessions.exists(&id));

        let second = match sessions.end(&SessionEndParams { session_id: id }).await {
            Outcome::Ok { data } => data,
            other => panic!("expected ended session, got {other:?}"),
        };
        assert_eq!(second, first);

        let unknown = SessionId::new();
        let ended = match sessions
            .end(&SessionEndParams {
                session_id: unknown,
            })
            .await
        {
            Outcome::Ok { data } => data,
            other => panic!("expected ok, got {other:?}"),
        };
        assert_eq!(
            ended,
            SessionData {
                session_id: unknown,
                workspace: None,
                name: None,
                state: SessionState::Ended,
                services: Vec::new(),
            }
        );

        assert_no_containers_or_networks(&harness.fake, harness.workspace.path());
    }

    #[tokio::test]
    async fn sessions_get_distinct_networks_containers_and_endpoints() {
        let mut harness = Harness::new();
        let workspace = harness.write_config();
        let sessions = harness.sessions(Duration::from_millis(1500)).await;

        let first = create(&sessions, &workspace, None).await;
        let second = create(&sessions, &workspace, None).await;
        assert_ne!(first.session_id, second.session_id);
        assert_ne!(
            first.services[0].endpoint, second.services[0].endpoint,
            "each Session publishes its own host port"
        );

        let invocations = invocations(&harness.fake);
        for id in [first.session_id, second.session_id] {
            assert!(contains(
                &invocations,
                &["network".to_owned(), "create".to_owned()]
                    .into_iter()
                    .chain(label_args(&[
                        ("dev.tessik.session", id.to_string()),
                        ("dev.tessik.workspace", workspace.clone()),
                    ]))
                    .chain([format!("tessik-{id}")])
                    .collect::<Vec<_>>()
            ));
            assert!(
                harness
                    .fake
                    .state_dir()
                    .join("containers")
                    .join(format!("tessik-{id}-web.json"))
                    .exists()
            );
        }

        // Ending one Session leaves the other untouched.
        let ended = match sessions
            .end(&SessionEndParams {
                session_id: first.session_id,
            })
            .await
        {
            Outcome::Ok { data } => data,
            other => panic!("expected ended session, got {other:?}"),
        };
        assert_eq!(ended.state, SessionState::Ended);
        assert!(!sessions.exists(&first.session_id));
        assert!(sessions.exists(&second.session_id));
        assert!(
            harness
                .fake
                .state_dir()
                .join("containers")
                .join(format!("tessik-{}-web.json", second.session_id))
                .exists()
        );
        assert!(
            state_document(&harness.fake, "networks.json")
                .get(format!("tessik-{}", second.session_id))
                .is_some()
        );

        let _ = sessions
            .end(&SessionEndParams {
                session_id: second.session_id,
            })
            .await;
        assert_no_containers_or_networks(&harness.fake, harness.workspace.path());
    }

    #[tokio::test]
    async fn second_session_with_unchanged_lockfiles_skips_setup() {
        let mut harness = Harness::new();
        let workspace = harness.write_config();
        let sessions = harness.sessions(Duration::from_millis(1500)).await;

        let first = create(&sessions, &workspace, None).await;
        assert_eq!(first.state, SessionState::Ready);
        let _ = sessions
            .end(&SessionEndParams {
                session_id: first.session_id,
            })
            .await;

        harness.fake.clear_trace().expect("clear trace");
        let second = create(&sessions, &workspace, None).await;

        assert_eq!(second.state, SessionState::Ready);
        let invocations = invocations(&harness.fake);
        assert!(
            !invocations.iter().any(|argv| is_setup_exec(argv)),
            "unchanged lockfiles should reuse the cached setup: {invocations:?}"
        );
    }

    #[tokio::test]
    async fn changed_lockfile_reruns_setup() {
        let mut harness = Harness::new();
        let workspace = harness.write_config();
        let sessions = harness.sessions(Duration::from_millis(1500)).await;

        let first = create(&sessions, &workspace, None).await;
        assert_eq!(first.state, SessionState::Ready);
        let first_volume = created_volumes(&invocations(&harness.fake))
            .into_iter()
            .next()
            .expect("the first Session creates a cache volume");
        let _ = sessions
            .end(&SessionEndParams {
                session_id: first.session_id,
            })
            .await;

        fs::write(
            harness.workspace.path().join("package-lock.json"),
            "lock-v1",
        )
        .expect("write lockfile");
        harness.fake.clear_trace().expect("clear trace");
        let second = create(&sessions, &workspace, None).await;

        assert_eq!(second.state, SessionState::Ready);
        let invocations = invocations(&harness.fake);
        assert!(
            invocations.iter().any(|argv| is_setup_exec(argv)),
            "a changed lockfile should rerun setup: {invocations:?}"
        );
        let second_volume = created_volumes(&invocations)
            .into_iter()
            .next()
            .expect("the second Session creates a cache volume");
        assert_ne!(
            first_volume, second_volume,
            "a changed key should name a distinct cache volume"
        );
    }

    #[tokio::test]
    async fn failed_setup_leaves_no_marker_and_retry_reruns_setup() {
        let mut harness = Harness::new();
        let workspace = harness.write_config();
        harness
            .fake
            .scenario(json!({
                "exec_failures": [{
                    "match": ["npm", "install"],
                    "exit_code": 2,
                    "stderr": "boom",
                }],
            }))
            .expect("scenario");
        let sessions = harness.sessions(Duration::from_millis(500)).await;

        let outcome = sessions
            .create(&SessionCreateParams {
                workspace: workspace.clone(),
                name: None,
            })
            .await;
        let error = match outcome {
            Outcome::Error { error } => error,
            other => panic!("expected setup failure, got {other:?}"),
        };
        assert_eq!(error.code, SETUP_FAILED);
        assert!(
            markers(harness.data.path()).is_empty(),
            "a failed setup must record no completion marker"
        );

        harness.fake.scenario(json!({})).expect("reset scenario");
        harness.fake.clear_trace().expect("clear trace");
        let data = create(&sessions, &workspace, None).await;

        assert_eq!(data.state, SessionState::Ready);
        let invocations = invocations(&harness.fake);
        assert!(
            invocations.iter().any(|argv| is_setup_exec(argv)),
            "a retry after a failed setup should rerun setup: {invocations:?}"
        );
    }

    #[tokio::test]
    async fn missing_cache_volume_invalidates_the_marker() {
        let mut harness = Harness::new();
        let workspace = harness.write_config();
        let sessions = harness.sessions(Duration::from_millis(1500)).await;

        let first = create(&sessions, &workspace, None).await;
        let volume = created_volumes(&invocations(&harness.fake))
            .into_iter()
            .next()
            .expect("the first Session creates a cache volume");
        let _ = sessions
            .end(&SessionEndParams {
                session_id: first.session_id,
            })
            .await;
        assert_eq!(markers(harness.data.path()).len(), 1);

        let status = std::process::Command::new(harness.fake.binary())
            .args(["volume", "rm", &volume])
            .envs(harness.fake.env())
            .status()
            .expect("run the fake runtime");
        assert!(status.success(), "removing the cache volume should succeed");
        assert!(
            state_document(&harness.fake, "volumes.json")
                .get(volume.as_str())
                .is_none(),
            "the cache volume should be gone before the next Session"
        );

        harness.fake.clear_trace().expect("clear trace");
        let second = create(&sessions, &workspace, None).await;

        assert_eq!(second.state, SessionState::Ready);
        let invocations = invocations(&harness.fake);
        assert!(
            invocations.iter().any(|argv| is_setup_exec(argv)),
            "a missing cache volume should invalidate the marker and rerun setup: {invocations:?}"
        );
        assert!(
            state_document(&harness.fake, "volumes.json")
                .get(volume.as_str())
                .is_some(),
            "the next Session should recreate the cache volume"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unremovable_stale_marker_fails_provisioning_without_running_setup() {
        use std::os::unix::fs::PermissionsExt;

        let mut harness = Harness::new();
        let workspace = harness.write_config();
        let sessions = harness.sessions(Duration::from_millis(1500)).await;

        let first = create(&sessions, &workspace, None).await;
        assert_eq!(first.state, SessionState::Ready);
        let volume = created_volumes(&invocations(&harness.fake))
            .into_iter()
            .next()
            .expect("the first Session creates a cache volume");
        let _ = sessions
            .end(&SessionEndParams {
                session_id: first.session_id,
            })
            .await;
        assert_eq!(
            markers(harness.data.path()).len(),
            1,
            "a completed setup records a marker"
        );

        // A volume can disappear between Sessions; the marker then lies.
        let status = std::process::Command::new(harness.fake.binary())
            .args(["volume", "rm", &volume])
            .envs(harness.fake.env())
            .status()
            .expect("run the fake runtime");
        assert!(status.success(), "removing the cache volume should succeed");

        // Make removing the stale marker fail, so provisioning cannot clear it.
        let marker_dir = harness.data.path().join("setup-cache");
        fs::set_permissions(&marker_dir, fs::Permissions::from_mode(0o555))
            .expect("make the marker directory read-only");
        harness.fake.clear_trace().expect("clear trace");

        let outcome = sessions
            .create(&SessionCreateParams {
                workspace: workspace.clone(),
                name: None,
            })
            .await;
        let error = match outcome {
            Outcome::Error { error } => error,
            other => panic!("expected a provisioning failure, got {other:?}"),
        };
        assert_eq!(error.code, PROVISION_FAILED);
        let data = error.data.expect("provisioning failure data");
        assert_eq!(data["step"], "cache");
        let traced = invocations(&harness.fake);
        assert!(
            !traced.iter().any(|argv| is_setup_exec(argv)),
            "a rerun must never start with a marker the cache cannot trust: {traced:?}"
        );

        // Once the marker can be cleared, the next Session reruns setup.
        fs::set_permissions(&marker_dir, fs::Permissions::from_mode(0o755))
            .expect("restore the marker directory");
        harness.fake.clear_trace().expect("clear trace");
        let second = create(&sessions, &workspace, None).await;
        assert_eq!(second.state, SessionState::Ready);
        let invocations = invocations(&harness.fake);
        assert!(
            invocations.iter().any(|argv| is_setup_exec(argv)),
            "a cleared marker should rerun setup: {invocations:?}"
        );
    }

    #[tokio::test]
    async fn concurrent_sessions_for_one_workspace_run_setup_once() {
        let mut harness = Harness::new();
        let workspace = harness.write_config();
        let sessions = harness.sessions(Duration::from_millis(1500)).await;

        let (first, second) = tokio::join!(
            create(&sessions, &workspace, None),
            create(&sessions, &workspace, None),
        );

        assert_eq!(first.state, SessionState::Ready);
        assert_eq!(second.state, SessionState::Ready);
        assert_ne!(first.session_id, second.session_id);

        let invocations = invocations(&harness.fake);
        let setup_runs = invocations
            .iter()
            .filter(|argv| is_setup_exec(argv))
            .count();
        assert_eq!(
            setup_runs, 1,
            "two Sessions sharing a cache key must run setup once: {invocations:?}"
        );
    }
}
