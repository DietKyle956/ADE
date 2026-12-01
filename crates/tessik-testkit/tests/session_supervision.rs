//! Black-box Contract tests for post-readiness health supervision.
//!
//! Every test spawns the real `tessikd` binary pointed at the scripted fake
//! container runtime, creates a Session whose single Service declares an HTTP
//! health probe, then observes supervision only through the fake runtime's
//! public trace, its emulated container state, and the Contract envelope.
//! Restarts and failures are never inferred from daemon internals.

use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tessik_protocol::method::Method;
use tessik_protocol::{
    Client, Outcome, ServiceState, ServiceStatus, SessionData, SessionId, SessionState,
};
use tessik_testkit::{
    DaemonPaths, FakeRuntime, Invocation, TestDaemon, TestDaemonConfig, Workspace,
};

/// Fixture Workspace: one app Service with a TCP readiness probe and an HTTP
/// health probe, plus a setup command that always succeeds.
const FIXTURE: &str = r#"app_url = "http://127.0.0.1:3000"

[setup]
command = ["true"]

[[services]]
name = "web"
role = "app"
ports = [3000]
readiness = { tcp_port = 3000 }
health = { interval_seconds = 1, http_path = "/health" }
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
    /// supervision settings are tightened so tests observe health checks and
    /// restarts within bounded deadlines.
    async fn spawn() -> Self {
        Self::spawn_with_window(60_000).await
    }

    /// Spawns a daemon with `TESSIK_RESTART_WINDOW_MS` set to `window_ms`.
    ///
    /// Every other setting matches [`Contract::spawn`]. A compressed window
    /// lets a test prove that restarts spread further apart than the window do
    /// not accumulate toward the restart threshold.
    async fn spawn_with_window(window_ms: u64) -> Self {
        let fake = FakeRuntime::new().expect("fake runtime should initialize");
        let podman = fake
            .install("podman")
            .expect("podman stand-in should install");

        let mut env = fake.env();
        env.push((OsString::from("TESSIK_RUNTIME"), podman.into_os_string()));
        let window = window_ms.to_string();
        for (key, value) in [
            ("TESSIK_READINESS_TIMEOUT_MS", "600"),
            ("TESSIK_HEALTH_INTERVAL_MS", "50"),
            ("TESSIK_RESTART_THRESHOLD", "3"),
            ("TESSIK_RESTART_WINDOW_MS", window.as_str()),
        ] {
            env.push((OsString::from(key), OsString::from(value)));
        }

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
    async fn create(&self, workspace: &Path) -> Outcome<Value> {
        self.client
            .request::<Value>(
                Method::SessionCreate,
                json!({"workspace": workspace.to_string_lossy()}),
            )
            .await
            .expect("session.create should answer with an envelope")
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

/// Creates a Workspace carrying the fixture `tessik.toml`.
fn fixture_workspace() -> Workspace {
    let workspace = Workspace::new().expect("Workspace should be created");
    workspace
        .write("tessik.toml", FIXTURE)
        .expect("tessik.toml should be written");
    workspace
}

/// Decodes a Session result from an `ok` or `degraded` envelope.
fn session_data(outcome: &Outcome<Value>) -> SessionData {
    match outcome {
        Outcome::Ok { data } | Outcome::Degraded { data } => {
            serde_json::from_value(data.clone()).expect("Session result should decode")
        }
        Outcome::Error { error } => panic!("expected a Session result, got {error:?}"),
    }
}

/// Creates the fixture Session and asserts it became ready.
async fn create_ready(contract: &Contract, workspace: &Workspace) -> SessionData {
    let outcome = contract.create(workspace.path()).await;
    assert!(
        matches!(outcome, Outcome::Ok { .. }),
        "a ready Session should be an ok envelope, got {outcome:?}"
    );
    let session = session_data(&outcome);
    assert_eq!(session.state, SessionState::Ready);
    let web = service(&session, "web");
    assert_eq!(
        web.state,
        ServiceState::Ready,
        "web should be ready before supervision starts: {session:?}"
    );
    session
}

/// Returns the named Service entry from a Session result.
fn service<'a>(session: &'a SessionData, name: &str) -> &'a ServiceStatus {
    session
        .services
        .iter()
        .find(|service| service.name == name)
        .unwrap_or_else(|| panic!("Session should report the {name} Service: {session:?}"))
}

/// Returns every traced argv whose leading words match `prefix`.
fn matching<'a>(invocations: &'a [Invocation], prefix: &[&str]) -> Vec<&'a [String]> {
    invocations
        .iter()
        .map(|invocation| invocation.argv.as_slice())
        .filter(|argv| {
            argv.len() >= prefix.len()
                && argv
                    .iter()
                    .zip(prefix)
                    .all(|(argument, expected)| argument.as_str() == *expected)
        })
        .collect()
}

/// Reads the value of a two-word flag such as `--name <value>`.
fn flag_value<'a>(argv: &'a [String], flag: &str) -> Option<&'a str> {
    argv.iter()
        .position(|argument| argument == flag)
        .and_then(|index| argv.get(index + 1))
        .map(String::as_str)
}

/// Returns the container name the daemon passed to the single create.
fn container_name(fake: &FakeRuntime) -> String {
    let invocations = fake.invocations().expect("trace should parse");
    let creates = matching(&invocations, &["create"]);
    assert_eq!(
        creates.len(),
        1,
        "expected exactly one container create: {creates:?}"
    );
    flag_value(creates[0], "--name")
        .expect("container create should name its container")
        .to_owned()
}

/// Returns every traced argv, for informative panic messages.
fn traced(fake: &FakeRuntime) -> Vec<Vec<String>> {
    fake.invocations()
        .expect("trace should parse")
        .into_iter()
        .map(|invocation| invocation.argv)
        .collect()
}

/// Counts traced `start <name>` invocations.
fn start_count(fake: &FakeRuntime, name: &str) -> usize {
    let invocations = fake.invocations().expect("trace should parse");
    matching(&invocations, &["start", name]).len()
}

/// Polls the trace until at least `expected` `start <name>` invocations exist.
async fn wait_for_starts(
    fake: &FakeRuntime,
    name: &str,
    expected: usize,
    timeout: Duration,
) -> usize {
    let deadline = Instant::now() + timeout;
    loop {
        let observed = start_count(fake, name);
        if observed >= expected {
            return observed;
        }
        if Instant::now() >= deadline {
            panic!(
                "expected at least {expected} `start {name}` invocations within {timeout:?}, \
                 saw {observed}; trace: {:?}",
                traced(fake)
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Reads the emulated lifecycle status of `name`, if the record exists.
fn container_status(fake: &FakeRuntime, name: &str) -> Option<String> {
    let path = fake
        .state_dir()
        .join("containers")
        .join(format!("{name}.json"));
    let text = fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value
        .get("status")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// Polls emulated container state until `name` is running again.
///
/// A restart is traced before the fake finishes starting the holder, so a
/// crash issued the instant the trace appears could race that start. Waiting
/// for the emulated status to become `running` makes each crash land on a
/// live container regardless of scheduler timing.
async fn wait_until_running(fake: &FakeRuntime, name: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let status = container_status(fake, name);
        if status.as_deref() == Some("running") {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "container `{name}` never reached running within {timeout:?}; \
                 last status {status:?}"
            );
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// An exit is detected, restarted, and surfaced by `session.end`.
#[tokio::test]
async fn exit_is_restarted_and_end_reports_restart_count() {
    let contract = Contract::spawn().await;
    let workspace = fixture_workspace();

    let created = create_ready(&contract, &workspace).await;
    let name = container_name(&contract.fake);
    assert_eq!(
        start_count(&contract.fake, &name),
        1,
        "create should start web exactly once: {:?}",
        traced(&contract.fake)
    );

    contract
        .fake
        .control(&["crash", name.as_str()])
        .expect("crash control should run");
    wait_for_starts(&contract.fake, &name, 2, Duration::from_secs(10)).await;
    wait_until_running(&contract.fake, &name, Duration::from_secs(10)).await;

    let ended = contract.end(created.session_id).await;
    assert!(
        matches!(ended, Outcome::Ok { .. }),
        "session.end should answer ok, got {ended:?}"
    );
    let ended = session_data(&ended);
    assert_eq!(ended.state, SessionState::Ended);

    let web = service(&ended, "web");
    assert!(
        web.restart_count >= 1,
        "the end result should report at least one restart: {web:?}"
    );
    assert!(
        web.last_error.is_some(),
        "the end result should report the crash: {web:?}"
    );

    contract.shut_down().await;
}

/// A crash loop stops at the threshold and leaves the Service failed.
#[tokio::test]
async fn crash_loop_marks_service_failed_and_stops_restarting() {
    let contract = Contract::spawn().await;
    let workspace = fixture_workspace();

    let created = create_ready(&contract, &workspace).await;
    let name = container_name(&contract.fake);

    for restart in 1..=3 {
        contract
            .fake
            .control(&["crash", name.as_str()])
            .expect("crash control should run");
        wait_for_starts(&contract.fake, &name, 1 + restart, Duration::from_secs(20)).await;
        wait_until_running(&contract.fake, &name, Duration::from_secs(20)).await;
    }

    contract
        .fake
        .control(&["crash", name.as_str()])
        .expect("crash control should run");
    tokio::time::sleep(Duration::from_secs(1)).await;
    let observed = start_count(&contract.fake, &name);
    assert_eq!(
        observed,
        4,
        "supervision should stop restarting after the threshold; trace: {:?}",
        traced(&contract.fake)
    );

    let ended = contract.end(created.session_id).await;
    assert!(
        matches!(ended, Outcome::Ok { .. }),
        "session.end should answer ok, got {ended:?}"
    );
    let ended = session_data(&ended);
    assert_eq!(ended.state, SessionState::Ended);

    let web = service(&ended, "web");
    assert_eq!(
        web.restart_count, 3,
        "the end result should report exactly the three allowed restarts: {web:?}"
    );
    assert_eq!(
        web.state,
        ServiceState::Failed,
        "a Service past the restart threshold should stay failed: {web:?}"
    );
    assert!(
        web.last_error.is_some(),
        "a failed Service should report its last error: {web:?}"
    );
    assert_eq!(
        web.log_tail.matches("simulated crash").count(),
        3,
        "each observed crash should be captured once, not re-appended: {web:?}"
    );

    contract.shut_down().await;
}

/// A restart whose start fails marks the Service failed and keeps the error.
#[tokio::test]
async fn restart_failure_marks_the_service_failed() {
    let contract = Contract::spawn().await;
    let workspace = fixture_workspace();

    let created = create_ready(&contract, &workspace).await;
    let name = container_name(&contract.fake);
    contract
        .fake
        .scenario(json!({"start_failures": ["web"]}))
        .expect("start-failure scenario should be written");

    contract
        .fake
        .control(&["crash", name.as_str()])
        .expect("crash control should run");
    wait_for_starts(&contract.fake, &name, 2, Duration::from_secs(20)).await;
    // The failed start is traced before the daemon turns the runtime error
    // into a failed Service, so settle before the destructive `end`.
    tokio::time::sleep(Duration::from_secs(2)).await;

    let ended = contract.end(created.session_id).await;
    assert!(
        matches!(ended, Outcome::Ok { .. }),
        "session.end should answer ok, got {ended:?}"
    );
    let ended = session_data(&ended);
    assert_eq!(ended.state, SessionState::Ended);

    let web = service(&ended, "web");
    assert_eq!(
        web.restart_count, 1,
        "the single attempted restart should be counted: {web:?}"
    );
    assert_eq!(
        web.state,
        ServiceState::Failed,
        "a restart that cannot start its container should fail the Service: {web:?}"
    );
    let last_error = web
        .last_error
        .as_deref()
        .expect("a failed Service should report the failed restart");
    assert!(
        last_error.contains("restart failed"),
        "last_error should report the failed restart: {last_error:?}"
    );

    contract.shut_down().await;
}

/// Restarts spaced wider than the window never trip the threshold.
#[tokio::test]
async fn restart_window_expiry_keeps_the_service_restarting() {
    let contract = Contract::spawn_with_window(150).await;
    let workspace = fixture_workspace();

    let created = create_ready(&contract, &workspace).await;
    let name = container_name(&contract.fake);

    for restart in 1..=3 {
        contract
            .fake
            .control(&["crash", name.as_str()])
            .expect("crash control should run");
        wait_for_starts(&contract.fake, &name, 1 + restart, Duration::from_secs(20)).await;
        wait_until_running(&contract.fake, &name, Duration::from_secs(20)).await;
    }

    let ended = contract.end(created.session_id).await;
    assert!(
        matches!(ended, Outcome::Ok { .. }),
        "session.end should answer ok, got {ended:?}"
    );
    let ended = session_data(&ended);
    assert_eq!(ended.state, SessionState::Ended);

    let web = service(&ended, "web");
    assert_eq!(
        web.restart_count, 3,
        "every restart outside the window should still count: {web:?}"
    );
    assert_eq!(
        web.state,
        ServiceState::Exited,
        "a Service inside its restart budget is only reported exited by end, not failed: {web:?}"
    );
    assert!(
        !matches!(web.state, ServiceState::Failed),
        "restarts older than the window must not accumulate toward the threshold: {web:?}"
    );

    contract.shut_down().await;
}

/// A healthy Service is never restarted.
#[tokio::test]
async fn healthy_service_is_not_restarted() {
    let contract = Contract::spawn().await;
    let workspace = fixture_workspace();

    let created = create_ready(&contract, &workspace).await;
    let name = container_name(&contract.fake);

    tokio::time::sleep(Duration::from_millis(500)).await;

    let ended = contract.end(created.session_id).await;
    assert!(
        matches!(ended, Outcome::Ok { .. }),
        "session.end should answer ok, got {ended:?}"
    );
    let ended = session_data(&ended);
    assert_eq!(ended.state, SessionState::Ended);

    let web = service(&ended, "web");
    assert_eq!(
        web.restart_count, 0,
        "a healthy Service should never restart: {web:?}"
    );
    let observed = start_count(&contract.fake, &name);
    assert_eq!(
        observed,
        1,
        "health probes should not start the container again; trace: {:?}",
        traced(&contract.fake)
    );

    contract.shut_down().await;
}

/// A failed HTTP health probe triggers a restart.
#[tokio::test]
async fn failed_http_health_triggers_restart() {
    let contract = Contract::spawn().await;
    let workspace = fixture_workspace();

    let created = create_ready(&contract, &workspace).await;
    let name = container_name(&contract.fake);

    contract
        .fake
        .scenario(json!({"http_status": {"web": 503}}))
        .expect("health scenario should be written");
    wait_for_starts(&contract.fake, &name, 2, Duration::from_secs(10)).await;
    wait_until_running(&contract.fake, &name, Duration::from_secs(10)).await;

    let ended = contract.end(created.session_id).await;
    assert!(
        matches!(ended, Outcome::Ok { .. }),
        "session.end should answer ok, got {ended:?}"
    );
    let ended = session_data(&ended);
    assert_eq!(ended.state, SessionState::Ended);

    let web = service(&ended, "web");
    assert!(
        web.restart_count >= 1,
        "a failed health probe should restart the Service: {web:?}"
    );
    let last_error = web
        .last_error
        .as_deref()
        .expect("a restarted Service should report the health failure");
    assert!(
        last_error.to_lowercase().contains("health"),
        "last_error should mention the health failure: {last_error:?}"
    );

    contract.shut_down().await;
}
