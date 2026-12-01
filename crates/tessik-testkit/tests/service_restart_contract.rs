//! Black-box Contract tests for the `service_restart` Tool.
//!
//! Every test spawns the real `tessikd` binary pointed at the scripted fake
//! container runtime, then drives `tools.call` with name `service_restart`
//! over a real Unix socket. Nothing here reaches into daemon internals: the
//! restarted container, the runtime argv it produced, the setup rerun, and the
//! readiness wait are observed only through the Contract envelope and the fake
//! runtime's public trace.

use std::ffi::OsString;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tessik_protocol::{
    Client, INVALID_ARGUMENTS, Method, Outcome, PROVISION_FAILED, SERVICE_NOT_FOUND, ServiceRole,
    ServiceState, ServiceStatus, SessionData, SessionId, SessionState, ToolError, UNKNOWN_SESSION,
};
use tessik_testkit::{
    DaemonPaths, FakeRuntime, Invocation, TestDaemon, TestDaemonConfig, Workspace,
};

/// Lockfile the setup cache key hashes.
const LOCKFILE: &str = "package-lock.json";

/// Lockfile contents for the first Session and an unchanged restart.
const LOCKFILE_CONTENTS: &str = "{\"lockfileVersion\":3}\n";

/// Lockfile contents that must invalidate the cached setup result.
const LOCKFILE_CONTENTS_CHANGED: &str = "{\"lockfileVersion\":3,\"packages\":{}}\n";

/// Fixture Workspace: one app Service, one backing Service, and a Setup
/// command whose cache key covers the declared lockfile and cache directory.
const FIXTURE: &str = r#"app_url = "http://127.0.0.1:3000"

[setup]
command = ["npm", "install"]
working_dir = "/workspace"
lockfiles = ["package-lock.json"]
cache_dirs = ["/workspace/node_modules"]

[[services]]
name = "web"
role = "app"
ports = [3000]
readiness = { tcp_port = 3000 }

[[services]]
name = "db"
role = "backing"
image = "docker.io/library/postgres:16"
command = ["postgres"]
ports = [5432]
readiness = { tcp_port = 5432 }
"#;

/// A spawned daemon, its negotiated client, and the fake runtime it drives.
struct Contract {
    fake: FakeRuntime,
    daemon: TestDaemon,
    client: Client,
}

impl Contract {
    /// Spawns a daemon whose only container runtime is the fake Podman copy.
    ///
    /// `TESSIK_RUNTIME` names the installed stand-in, so detection never
    /// consults `PATH`, and the fake's state/trace/scenario variables reach
    /// the runtime children through the daemon's inherited environment. The
    /// readiness deadline is short so a broken fixture fails fast.
    async fn spawn() -> Self {
        let fake = FakeRuntime::new().expect("fake runtime should initialize");
        let podman = fake
            .install("podman")
            .expect("podman stand-in should install");

        let mut env = fake.env();
        env.push((OsString::from("TESSIK_RUNTIME"), podman.into_os_string()));
        env.push((
            OsString::from("TESSIK_READINESS_TIMEOUT_MS"),
            OsString::from("600"),
        ));

        let daemon = TestDaemon::spawn_with(TestDaemonConfig {
            paths: DaemonPaths::Flags,
            daemon_binary: None,
            cli_binary: None,
            env,
        })
        .await
        .expect("daemon should spawn");
        let client = daemon.connect().await.expect("client should connect");

        Self {
            fake,
            daemon,
            client,
        }
    }

    /// Sends `session.create` for `workspace` and decodes the raw envelope.
    async fn create(&self, workspace: &Workspace) -> Outcome<Value> {
        self.client
            .request::<Value>(
                Method::SessionCreate,
                json!({"workspace": workspace.path().to_string_lossy()}),
            )
            .await
            .expect("session.create should answer with an envelope")
    }

    /// Sends `tools.call` with name `service_restart` and decodes the raw
    /// envelope.
    async fn restart(&self, session_id: SessionId, arguments: Value) -> Outcome<Value> {
        self.client
            .request::<Value>(
                Method::ToolsCall,
                json!({
                    "name": "service_restart",
                    "arguments": arguments,
                    "session_id": session_id,
                }),
            )
            .await
            .expect("tools.call should answer with an envelope")
    }

    /// Sends `session.end` for `session_id` and decodes the raw envelope.
    async fn end(&self, session_id: SessionId) -> Outcome<Value> {
        self.client
            .request::<Value>(
                Method::SessionEnd,
                json!({"session_id": session_id.to_string()}),
            )
            .await
            .expect("session.end should answer with an envelope")
    }

    /// Closes the connection and stops the daemon through the Contract's own
    /// shutdown path.
    async fn shut_down(self) {
        self.client.close().await;
        self.daemon
            .shutdown()
            .await
            .expect("daemon should shut down cleanly");
    }
}

/// Creates a Workspace carrying the fixture `tessik.toml` and lockfile.
fn fixture_workspace() -> Workspace {
    let workspace = Workspace::new().expect("Workspace should be created");
    workspace
        .write("tessik.toml", FIXTURE)
        .expect("tessik.toml should be written");
    workspace
        .write(LOCKFILE, LOCKFILE_CONTENTS)
        .expect("package-lock.json should be written");
    workspace
}

/// Creates the one ready Session a test drives `service_restart` against.
async fn create_session(contract: &Contract, workspace: &Workspace) -> SessionData {
    let outcome = contract.create(workspace).await;
    let session = session_data(&outcome);
    assert_eq!(session.state, SessionState::Ready);
    session
}

/// Ends the Session and asserts the envelope is `ok`.
async fn end_session(contract: &Contract, session: &SessionData) {
    let ended = contract.end(session.session_id).await;
    assert!(
        matches!(ended, Outcome::Ok { .. }),
        "the Session should end cleanly, got {ended:?}"
    );
}

/// Asserts the outcome is the expected domain error envelope.
fn expect_error<'a>(outcome: &'a Outcome<Value>, expected: &str) -> &'a ToolError {
    match outcome {
        Outcome::Error { error } => {
            assert_eq!(error.code, expected, "unexpected domain error: {error:?}");
            error
        }
        other => panic!("expected the {expected} error envelope, got {other:?}"),
    }
}

/// Decodes the data of an `ok` or `degraded` envelope as a `SessionData`.
fn session_data(outcome: &Outcome<Value>) -> SessionData {
    match outcome {
        Outcome::Ok { data } | Outcome::Degraded { data } => {
            serde_json::from_value(data.clone()).expect("Session data should decode")
        }
        Outcome::Error { error } => panic!("expected a Session result, got {error:?}"),
    }
}

/// Decodes the data of an `ok` envelope as the restarted `ServiceStatus`.
fn ok_status(outcome: &Outcome<Value>) -> ServiceStatus {
    match outcome {
        Outcome::Ok { data } => {
            serde_json::from_value(data.clone()).expect("restart result data should decode")
        }
        Outcome::Degraded { data } => panic!(
            "restart should have reached readiness, so it should be ok rather than degraded: {data:?}"
        ),
        Outcome::Error { error } => panic!("expected a restart result, got {error:?}"),
    }
}

/// Decodes the data of a `degraded` envelope as the unready `ServiceStatus`.
fn degraded_status(outcome: &Outcome<Value>) -> ServiceStatus {
    match outcome {
        Outcome::Degraded { data } => {
            serde_json::from_value(data.clone()).expect("restart result data should decode")
        }
        Outcome::Ok { data } => {
            panic!("readiness expired, so restart should be degraded rather than ok: {data:?}")
        }
        Outcome::Error { error } => panic!("expected a restart result, got {error:?}"),
    }
}

/// Returns every traced invocation, oldest first.
fn trace(contract: &Contract) -> Vec<Invocation> {
    contract.fake.invocations().expect("trace should parse")
}

/// Returns every traced runtime argv, oldest first.
fn argvs(invocations: &[Invocation]) -> Vec<&[String]> {
    invocations
        .iter()
        .map(|invocation| invocation.argv.as_slice())
        .collect()
}

/// Returns the first index of a `command` invocation naming `container`.
fn index_of(invocations: &[Invocation], command: &str, container: &str) -> Option<usize> {
    invocations.iter().position(|invocation| {
        invocation
            .argv
            .first()
            .is_some_and(|argument| argument == command)
            && invocation.argv.iter().any(|argument| argument == container)
    })
}

/// Returns every traced lifecycle invocation that mutates `container`.
fn mutations_for<'a>(invocations: &'a [Invocation], container: &str) -> Vec<&'a [String]> {
    argvs(invocations)
        .into_iter()
        .filter(|argv| {
            matches!(
                argv.first().map(String::as_str),
                Some("stop" | "rm" | "create" | "start")
            ) && argv.iter().any(|argument| argument == container)
        })
        .collect()
}

/// Returns the single traced create argv naming `container`.
fn container_create<'a>(invocations: &'a [Invocation], container: &str) -> &'a [String] {
    argvs(invocations)
        .into_iter()
        .find(|argv| {
            argv.first().is_some_and(|argument| argument == "create")
                && argv
                    .windows(2)
                    .any(|pair| pair[0] == "--name" && pair[1] == container)
        })
        .unwrap_or_else(|| {
            panic!("expected one create invocation for `{container}`: {invocations:?}")
        })
}

/// Returns every traced `exec` argv.
fn exec_argvs(invocations: &[Invocation]) -> Vec<&[String]> {
    argvs(invocations)
        .into_iter()
        .filter(|argv| argv.first().is_some_and(|argument| argument == "exec"))
        .collect()
}

/// Returns every volume name a `volume create` invocation ended with.
fn volume_names(invocations: &[Invocation]) -> Vec<String> {
    argvs(invocations)
        .into_iter()
        .filter(|argv| {
            argv.first().is_some_and(|argument| argument == "volume")
                && argv.get(1).is_some_and(|argument| argument == "create")
        })
        .filter_map(|argv| argv.last().cloned())
        .collect()
}

/// Returns every `-v` mount spec in one traced argv.
fn mount_specs(argv: &[String]) -> Vec<&str> {
    argv.windows(2)
        .filter(|pair| pair[0] == "-v")
        .map(|pair| pair[1].as_str())
        .collect()
}

/// Reports whether `argv` runs the Workspace setup command in `container`.
fn is_setup_exec(argv: &[String], container: &str) -> bool {
    argv.first().is_some_and(|argument| argument == "exec")
        && argv.iter().any(|argument| argument == container)
        && argv.len() >= 2
        && argv[argv.len() - 2] == "npm"
        && argv[argv.len() - 1] == "install"
}

#[tokio::test]
async fn restart_backing_service_returns_ready_and_recreates_only_it() {
    let contract = Contract::spawn().await;
    let workspace = fixture_workspace();
    let session = create_session(&contract, &workspace).await;
    contract.fake.clear_trace().expect("trace should clear");
    let container = format!("tessik-{}-db", session.session_id);
    let web = format!("tessik-{}-web", session.session_id);

    let outcome = contract
        .restart(session.session_id, json!({"service": "db"}))
        .await;
    let status = ok_status(&outcome);
    assert_eq!(status.name, "db");
    assert_eq!(status.role, ServiceRole::Backing);
    assert_eq!(status.state, ServiceState::Ready);
    assert!(
        status.endpoint.is_some(),
        "a ready backing Service should report its endpoint: {status:?}"
    );

    let invocations = trace(&contract);
    let stop = index_of(&invocations, "stop", &container)
        .unwrap_or_else(|| panic!("restart should stop `{container}`: {invocations:?}"));
    let remove = index_of(&invocations, "rm", &container)
        .unwrap_or_else(|| panic!("restart should remove `{container}`: {invocations:?}"));
    let create = index_of(&invocations, "create", &container)
        .unwrap_or_else(|| panic!("restart should recreate `{container}`: {invocations:?}"));
    let start = index_of(&invocations, "start", &container)
        .unwrap_or_else(|| panic!("restart should start `{container}`: {invocations:?}"));
    assert!(
        stop < remove,
        "restart should stop before removing: {invocations:?}"
    );
    assert!(
        remove < create,
        "restart should remove before recreating: {invocations:?}"
    );
    assert!(
        create < start,
        "restart should create before starting: {invocations:?}"
    );

    assert!(
        mutations_for(&invocations, &web).is_empty(),
        "restarting `db` must not touch the `web` container: {invocations:?}"
    );
    assert!(
        exec_argvs(&invocations).is_empty(),
        "a backing Service restart must not run setup: {invocations:?}"
    );

    end_session(&contract, &session).await;
    contract.shut_down().await;
}

#[tokio::test]
async fn restart_unknown_service_reports_service_not_found() {
    let contract = Contract::spawn().await;
    let workspace = fixture_workspace();
    let session = create_session(&contract, &workspace).await;
    contract.fake.clear_trace().expect("trace should clear");

    let outcome = contract
        .restart(session.session_id, json!({"service": "cache"}))
        .await;
    let error = expect_error(&outcome, SERVICE_NOT_FOUND);
    assert!(
        error.message.contains("cache"),
        "the error should name the unknown Service: {error:?}"
    );
    let data = error
        .data
        .as_ref()
        .unwrap_or_else(|| panic!("service_not_found should carry data: {error:?}"));
    assert_eq!(
        data.get("service").and_then(Value::as_str),
        Some("cache"),
        "the error should echo the unknown Service: {error:?}"
    );

    let invocations = trace(&contract);
    assert!(
        invocations.is_empty(),
        "an unknown Service must never reach the runtime: {invocations:?}"
    );

    end_session(&contract, &session).await;
    contract.shut_down().await;
}

#[tokio::test]
async fn restart_app_after_lockfile_change_reruns_setup_with_fresh_cache() {
    let contract = Contract::spawn().await;
    let workspace = fixture_workspace();
    let session = create_session(&contract, &workspace).await;
    let old_volumes = volume_names(&trace(&contract));
    assert!(
        !old_volumes.is_empty(),
        "provisioning should create the declared cache volume"
    );
    let web = format!("tessik-{}-web", session.session_id);
    let db = format!("tessik-{}-db", session.session_id);

    workspace
        .write(LOCKFILE, LOCKFILE_CONTENTS_CHANGED)
        .expect("changed lockfile should be written");
    contract.fake.clear_trace().expect("trace should clear");

    let outcome = contract
        .restart(session.session_id, json!({"service": "web"}))
        .await;
    let status = ok_status(&outcome);
    assert_eq!(status.name, "web");
    assert_eq!(status.role, ServiceRole::App);
    assert_eq!(status.state, ServiceState::Ready);

    let invocations = trace(&contract);
    let new_volume = volume_names(&invocations)
        .into_iter()
        .find(|name| !old_volumes.contains(name))
        .unwrap_or_else(|| {
            panic!("a changed lockfile should create a fresh cache volume: {invocations:?}")
        });

    let create = container_create(&invocations, &web);
    let expected_mount = format!("{new_volume}:/workspace/node_modules");
    assert!(
        mount_specs(create).contains(&expected_mount.as_str()),
        "the recreated app container should mount the fresh cache volume: {create:?}"
    );
    assert!(
        exec_argvs(&invocations)
            .into_iter()
            .any(|argv| is_setup_exec(argv, &web)),
        "a changed lockfile should rerun setup in the app container: {invocations:?}"
    );
    assert!(
        mutations_for(&invocations, &db).is_empty(),
        "restarting the app must not touch the `db` container: {invocations:?}"
    );

    end_session(&contract, &session).await;
    contract.shut_down().await;
}

#[tokio::test]
async fn restart_retry_after_failed_changed_key_reruns_setup() {
    let contract = Contract::spawn().await;
    let workspace = fixture_workspace();
    let session = create_session(&contract, &workspace).await;
    let web = format!("tessik-{}-web", session.session_id);

    workspace
        .write(LOCKFILE, LOCKFILE_CONTENTS_CHANGED)
        .expect("changed lockfile should be written");
    contract
        .fake
        .scenario(json!({"start_failures": ["web"]}))
        .expect("scenario should be written");
    let first = contract
        .restart(session.session_id, json!({"service": "web"}))
        .await;
    expect_error(&first, PROVISION_FAILED);

    contract
        .fake
        .scenario(json!({}))
        .expect("scenario should reset");
    contract.fake.clear_trace().expect("trace should clear");

    let retry = contract
        .restart(session.session_id, json!({"service": "web"}))
        .await;
    let status = ok_status(&retry);
    assert_eq!(status.name, "web");
    assert_eq!(status.role, ServiceRole::App);
    assert_eq!(status.state, ServiceState::Ready);

    let invocations = trace(&contract);
    assert!(
        exec_argvs(&invocations)
            .into_iter()
            .any(|argv| is_setup_exec(argv, &web)),
        "a retried changed-key restart must rerun setup instead of trusting \
         the half-provisioned cache: {invocations:?}"
    );

    end_session(&contract, &session).await;
    contract.shut_down().await;
}

#[tokio::test]
async fn restart_app_without_lockfile_change_skips_setup() {
    let contract = Contract::spawn().await;
    let workspace = fixture_workspace();
    let session = create_session(&contract, &workspace).await;
    contract.fake.clear_trace().expect("trace should clear");

    let outcome = contract
        .restart(session.session_id, json!({"service": "web"}))
        .await;
    let status = ok_status(&outcome);
    assert_eq!(status.name, "web");
    assert_eq!(status.role, ServiceRole::App);
    assert_eq!(status.state, ServiceState::Ready);

    let invocations = trace(&contract);
    assert!(
        exec_argvs(&invocations).is_empty(),
        "an unchanged cache key must skip setup: {invocations:?}"
    );

    end_session(&contract, &session).await;
    contract.shut_down().await;
}

#[tokio::test]
async fn restart_waits_for_readiness_and_returns_degraded_on_timeout() {
    let contract = Contract::spawn().await;
    let workspace = fixture_workspace();
    let session = create_session(&contract, &workspace).await;
    contract
        .fake
        .scenario(json!({"never_ready": ["db"]}))
        .expect("scenario should be written");
    contract.fake.clear_trace().expect("trace should clear");

    let started = Instant::now();
    let outcome = contract
        .restart(session.session_id, json!({"service": "db"}))
        .await;
    let elapsed = started.elapsed();

    let status = degraded_status(&outcome);
    assert_eq!(status.name, "db");
    assert_eq!(status.state, ServiceState::Starting);
    assert!(
        status.last_error.is_some(),
        "a Service that missed readiness should report its last error: {status:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(500),
        "restart should wait out the 600 ms readiness deadline, took {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(15),
        "restart should not outlive its readiness deadline by much, took {elapsed:?}"
    );

    contract
        .fake
        .scenario(json!({}))
        .expect("scenario should reset");
    end_session(&contract, &session).await;
    contract.shut_down().await;
}

#[tokio::test]
async fn restart_runtime_failure_is_provision_failed_and_marks_the_service_failed() {
    let contract = Contract::spawn().await;
    let workspace = fixture_workspace();
    let session = create_session(&contract, &workspace).await;
    contract
        .fake
        .scenario(json!({"start_failures": ["db"]}))
        .expect("scenario should be written");
    contract.fake.clear_trace().expect("trace should clear");

    let outcome = contract
        .restart(session.session_id, json!({"service": "db"}))
        .await;
    let error = expect_error(&outcome, PROVISION_FAILED);
    let data = error
        .data
        .as_ref()
        .unwrap_or_else(|| panic!("provision_failed should carry data: {error:?}"));
    assert_eq!(
        data.get("service").and_then(Value::as_str),
        Some("db"),
        "provision_failed should name the Service: {error:?}"
    );
    assert_eq!(
        data.get("session_id").and_then(Value::as_str),
        Some(session.session_id.to_string().as_str()),
        "provision_failed should name the Session: {error:?}"
    );

    let ended = contract.end(session.session_id).await;
    let ended = session_data(&ended);
    let db = ended
        .services
        .iter()
        .find(|service| service.name == "db")
        .unwrap_or_else(|| panic!("the ended Session should still report `db`: {ended:?}"));
    assert_eq!(db.state, ServiceState::Failed);
    assert!(
        db.last_error.is_some(),
        "a failed Service should carry its last error: {db:?}"
    );

    contract.shut_down().await;
}

#[tokio::test]
async fn restart_rejects_malformed_arguments() {
    let contract = Contract::spawn().await;
    let workspace = fixture_workspace();
    let session = create_session(&contract, &workspace).await;
    contract.fake.clear_trace().expect("trace should clear");

    let cases = [
        (json!({}), "service"),
        (json!({"service": 5}), "service"),
        (json!({"service": ""}), "service"),
        (json!({"service": "db", "extra": 1}), "extra"),
    ];
    for (arguments, argument) in cases {
        let outcome = contract
            .restart(session.session_id, arguments.clone())
            .await;
        let error = expect_error(&outcome, INVALID_ARGUMENTS);
        let data = error
            .data
            .as_ref()
            .unwrap_or_else(|| panic!("invalid_arguments should carry data: {error:?}"));
        assert_eq!(
            data.get("argument").and_then(Value::as_str),
            Some(argument),
            "the error should name `{argument}` for {arguments}: {error:?}"
        );
    }

    let invocations = trace(&contract);
    assert!(
        invocations.is_empty(),
        "malformed arguments must never reach the runtime: {invocations:?}"
    );

    end_session(&contract, &session).await;
    contract.shut_down().await;
}

#[tokio::test]
async fn restart_reports_unknown_session() {
    let contract = Contract::spawn().await;
    let unknown: SessionId = "00000000-0000-4000-8000-000000000001"
        .parse()
        .expect("literal should be a UUID");

    let outcome = contract.restart(unknown, json!({"service": "db"})).await;
    let error = expect_error(&outcome, UNKNOWN_SESSION);
    let data = error
        .data
        .as_ref()
        .unwrap_or_else(|| panic!("unknown_session should carry data: {error:?}"));
    assert_eq!(
        data.get("session_id").and_then(Value::as_str),
        Some(unknown.to_string().as_str()),
        "the error should echo the unknown Session id: {error:?}"
    );

    contract.shut_down().await;
}
