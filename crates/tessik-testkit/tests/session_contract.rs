//! Black-box Contract tests for Session lifecycle.
//!
//! Every test spawns the real `tessikd` binary pointed at the scripted fake
//! container runtime, then drives `session.create`, `session.end`, and
//! `tools.call` over a real Unix socket. Nothing here reaches into daemon
//! internals: provisioning, readiness, and teardown are observed only through
//! the Contract envelope, the fake runtime's public trace, its emulated state,
//! and a TCP connection to a published Service endpoint.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use tessik_protocol::method::Method;
use tessik_protocol::{
    Client, ErrorCode, INVALID_CONFIG, Outcome, SETUP_FAILED, ServiceRole, ServiceState,
    ServiceStatus, SessionData, SessionId, SessionState, ToolError,
};
use tessik_testkit::{
    DaemonPaths, FakeRuntime, Invocation, TestDaemon, TestDaemonConfig, Workspace,
};

/// Label the daemon stamps on every resource a Session owns.
const SESSION_LABEL: &str = "dev.tessik.session";
/// Label carrying the setup cache key shared by a Workspace's cache volumes.
const CACHE_KEY_LABEL: &str = "dev.tessik.cache-key";
/// Label naming the configured Service a container runs.
const SERVICE_LABEL: &str = "dev.tessik.service";
/// Label marking a resource as Tessik-owned.
const MANAGED_LABEL: &str = "dev.tessik.managed";

/// Fixture Workspace: one app Service with a TCP readiness probe, a setup
/// command, and one declared cache directory.
const FIXTURE: &str = r#"app_url = "http://127.0.0.1:3000"

[setup]
command = ["npm", "ci"]
lockfiles = ["package-lock.json"]
cache_dirs = ["/workspace/node_modules"]

[[services]]
name = "web"
role = "app"
command = ["npm", "run", "dev"]
ports = [3000]
readiness = { tcp_port = 3000 }
"#;

/// Fixture Workspace declaring two Services whose published order differs from
/// alphabetical order: the app Service precedes the backing Service.
const ORDERED_FIXTURE: &str = r#"app_url = "http://127.0.0.1:3000"

[setup]
command = ["npm", "ci"]
lockfiles = ["package-lock.json"]
cache_dirs = ["/workspace/node_modules"]

[[services]]
name = "web"
role = "app"
command = ["npm", "run", "dev"]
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

/// Lockfile contents whose setup result a Session may cache and reuse.
const LOCKFILE_A: &str = "{\"name\": \"tessik-fixture\", \"lockfileVersion\": 3}\n";

/// Different lockfile contents that must invalidate the cached setup result.
const LOCKFILE_B: &str =
    "{\"name\": \"tessik-fixture\", \"version\": \"2.0.0\", \"lockfileVersion\": 3}\n";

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
    /// the runtime children through the daemon's inherited environment.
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
    async fn create(&self, workspace: &Path, name: Option<&str>) -> Outcome<Value> {
        let mut params = json!({"workspace": workspace.to_string_lossy()});
        if let Some(name) = name {
            params["name"] = json!(name);
        }
        self.client
            .request::<Value>(Method::SessionCreate, params)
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

/// Creates a Workspace carrying the ordered two-Service fixture `tessik.toml`.
fn ordered_fixture_workspace() -> Workspace {
    let workspace = Workspace::new().expect("Workspace should be created");
    workspace
        .write("tessik.toml", ORDERED_FIXTURE)
        .expect("tessik.toml should be written");
    workspace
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

/// Decodes a Session result from an `ok` or `degraded` envelope.
fn session_data(outcome: &Outcome<Value>) -> SessionData {
    match outcome {
        Outcome::Ok { data } | Outcome::Degraded { data } => {
            serde_json::from_value(data.clone()).expect("Session result should decode")
        }
        Outcome::Error { error } => panic!("expected a Session result, got {error:?}"),
    }
}

/// Returns the named Service entry from a Session result.
fn service<'a>(session: &'a SessionData, name: &str) -> &'a ServiceStatus {
    session
        .services
        .iter()
        .find(|service| service.name == name)
        .unwrap_or_else(|| panic!("Session should report the {name} Service: {session:?}"))
}

/// Asserts the result echoes the Workspace path it was created from.
fn assert_workspace_echo(session: &SessionData, workspace: &Path) {
    let echoed = session
        .workspace
        .as_deref()
        .expect("Session result should echo its Workspace");
    let expected = fs::canonicalize(workspace).expect("Workspace should canonicalize");
    let actual = fs::canonicalize(echoed)
        .unwrap_or_else(|error| panic!("Session workspace {echoed:?} is not a path: {error}"));
    assert_eq!(actual, expected, "Session should echo the Workspace path");
}

/// Turns a Service endpoint into the authority a [`TcpStream`] dials.
fn endpoint_authority(endpoint: &str) -> &str {
    let without_scheme = endpoint
        .split_once("://")
        .map_or(endpoint, |(_, rest)| rest);
    without_scheme.split('/').next().unwrap_or(without_scheme)
}

/// Asserts a fresh TCP connection reaches `endpoint`.
fn assert_endpoint_reachable(endpoint: &str) {
    let authority = endpoint_authority(endpoint);
    let address = authority
        .to_socket_addrs()
        .unwrap_or_else(|error| panic!("endpoint {endpoint:?} is not dialable: {error}"))
        .next()
        .unwrap_or_else(|| panic!("endpoint {endpoint:?} resolved to no address"));
    TcpStream::connect_timeout(&address, Duration::from_secs(2))
        .unwrap_or_else(|error| panic!("endpoint {endpoint:?} refused a connection: {error}"));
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

/// Returns the single traced network create, failing on none or several.
fn network_create(invocations: &[Invocation]) -> &[String] {
    let matches = matching(invocations, &["network", "create"]);
    assert_eq!(
        matches.len(),
        1,
        "expected exactly one private network create: {matches:?}"
    );
    matches[0]
}

/// Returns the single traced container create, failing on none or several.
fn container_create(invocations: &[Invocation]) -> &[String] {
    let matches = matching(invocations, &["create"]);
    assert_eq!(
        matches.len(),
        1,
        "expected exactly one labelled container create: {matches:?}"
    );
    matches[0]
}

/// Reads one `--label key=value` pair from a traced argv.
fn label<'a>(argv: &'a [String], key: &str) -> Option<&'a str> {
    let mut index = 0;
    while index < argv.len() {
        let argument = argv[index].as_str();
        if argument == "--label" {
            let pair = argv.get(index + 1)?.as_str();
            if let Some((name, value)) = pair.split_once('=')
                && name == key
            {
                return Some(value);
            }
            index += 2;
        } else if let Some(pair) = argument.strip_prefix("--label=") {
            if let Some((name, value)) = pair.split_once('=')
                && name == key
            {
                return Some(value);
            }
            index += 1;
        } else {
            index += 1;
        }
    }
    None
}

/// Reads the value of a two-word flag such as `--name <value>`.
fn flag_value<'a>(argv: &'a [String], flag: &str) -> Option<&'a str> {
    argv.iter()
        .position(|argument| argument == flag)
        .and_then(|index| argv.get(index + 1))
        .map(String::as_str)
}

/// Reports whether the trace contains the removal described by `prefix`.
fn was_removed(invocations: &[Invocation], prefix: &[&str], name: &str) -> bool {
    invocations.iter().any(|invocation| {
        let argv = &invocation.argv;
        argv.len() > prefix.len()
            && argv
                .iter()
                .zip(prefix)
                .all(|(argument, expected)| argument.as_str() == *expected)
            && argv.iter().any(|argument| argument.as_str() == name)
    })
}

/// Asserts the container create binds the Workspace at `/workspace`.
fn assert_workspace_mount(argv: &[String], workspace: &Path) {
    let expected = fs::canonicalize(workspace).expect("Workspace should canonicalize");
    let mounted = argv.windows(2).any(|pair| {
        if pair[0] != "-v" {
            return false;
        }
        let Some((source, target)) = pair[1].rsplit_once(':') else {
            return false;
        };
        target == "/workspace" && fs::canonicalize(source).is_ok_and(|source| source == expected)
    });
    assert!(
        mounted,
        "container create should bind the Workspace at /workspace: {argv:?}"
    );
}

/// Reads the file names of the fake runtime's container records.
fn container_records(fake: &FakeRuntime) -> Vec<String> {
    let directory = fake.state_dir().join("containers");
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".json") && !name.ends_with(".ports.json"))
        .collect()
}

/// Reads the fake runtime's emulated volume state, treating absence as empty.
fn read_volumes(fake: &FakeRuntime) -> serde_json::Map<String, Value> {
    let path = fake.state_dir().join("volumes.json");
    match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str::<Value>(&text)
            .expect("volumes.json should be JSON")
            .as_object()
            .cloned()
            .expect("volumes.json should be an object"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::Map::new(),
        Err(error) => panic!("volumes.json should exist at {}: {error}", path.display()),
    }
}

/// Reads the fake runtime's emulated network state.
fn read_networks(fake: &FakeRuntime) -> serde_json::Map<String, Value> {
    let path = fake.state_dir().join("networks.json");
    let text = fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!("networks.json should exist at {}: {error}", path.display())
    });
    serde_json::from_str::<Value>(&text)
        .expect("networks.json should be JSON")
        .as_object()
        .cloned()
        .expect("networks.json should be an object")
}

/// Returns every traced `exec` that ran the fixture setup command.
///
/// The fixture setup is `npm ci`, so both words must appear in the argv; the
/// readiness and tool probes never run that command.
fn setup_executions(invocations: &[Invocation]) -> Vec<&[String]> {
    invocations
        .iter()
        .map(|invocation| invocation.argv.as_slice())
        .filter(|argv| {
            argv.first()
                .is_some_and(|argument| argument.as_str() == "exec")
                && argv.iter().any(|argument| argument.as_str() == "npm")
                && argv.iter().any(|argument| argument.as_str() == "ci")
        })
        .collect()
}

/// Returns the volume name of every traced `volume create`, oldest first.
fn volume_creates(invocations: &[Invocation]) -> Vec<String> {
    matching(invocations, &["volume", "create"])
        .into_iter()
        .map(|argv| {
            argv.last()
                .cloned()
                .unwrap_or_else(|| panic!("volume create should name a volume: {argv:?}"))
        })
        .collect()
}

/// Returns the single workspace cache volume created by a trace.
fn single_cache_volume(invocations: &[Invocation]) -> String {
    let volumes = volume_creates(invocations);
    assert_eq!(
        volumes.len(),
        1,
        "expected exactly one workspace cache volume create: {volumes:?}"
    );
    volumes
        .into_iter()
        .next()
        .expect("the length was asserted to be one")
}

#[tokio::test]
async fn ready_session_reports_a_reachable_endpoint_and_end_removes_resources() {
    let contract = Contract::spawn().await;
    let workspace = fixture_workspace();

    let outcome = contract.create(workspace.path(), Some("contract")).await;
    assert!(
        matches!(outcome, Outcome::Ok { .. }),
        "a ready Session should be an ok envelope, got {outcome:?}"
    );
    let session = session_data(&outcome);
    assert_eq!(session.state, SessionState::Ready);
    assert_workspace_echo(&session, workspace.path());
    assert_eq!(session.name.as_deref(), Some("contract"));

    let web = service(&session, "web");
    assert_eq!(web.role, ServiceRole::App);
    assert_eq!(web.state, ServiceState::Ready);
    let endpoint = web
        .endpoint
        .clone()
        .expect("a ready published Service should report an endpoint");
    assert_endpoint_reachable(&endpoint);

    let session_id = session.session_id.to_string();
    let invocations = contract.fake.invocations().expect("trace should parse");

    let network = network_create(&invocations);
    let network_name = network
        .last()
        .expect("network create should name a network")
        .as_str();
    assert_eq!(label(network, SESSION_LABEL), Some(session_id.as_str()));
    assert_eq!(label(network, MANAGED_LABEL), Some("true"));
    assert!(
        !network_name.is_empty() && network_name != "podman" && network_name != "bridge",
        "the Session network should be private: {network_name:?}"
    );

    let container = container_create(&invocations);
    assert_eq!(label(container, SESSION_LABEL), Some(session_id.as_str()));
    assert_eq!(label(container, SERVICE_LABEL), Some("web"));
    assert_eq!(flag_value(container, "--network"), Some(network_name));
    assert_workspace_mount(container, workspace.path());
    let container_name = flag_value(container, "--name")
        .expect("container create should name its container")
        .to_owned();

    let volume_creates = matching(&invocations, &["volume", "create"]);
    assert_eq!(
        volume_creates.len(),
        1,
        "a declared cache directory should create one named volume: {volume_creates:?}"
    );
    let volume_create = volume_creates[0];
    let volume_name = volume_create
        .last()
        .expect("volume create should name a volume")
        .clone();
    let canonical = fs::canonicalize(workspace.path())
        .expect("Workspace should canonicalize")
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        label(volume_create, "dev.tessik.workspace"),
        Some(canonical.as_str()),
        "a cache volume should be labelled with the canonical Workspace"
    );
    assert_eq!(
        label(volume_create, SESSION_LABEL),
        None,
        "cache volumes outlive the Session and must not carry its label"
    );
    let cache_key =
        label(volume_create, CACHE_KEY_LABEL).expect("a cache volume should carry its cache key");
    assert_eq!(cache_key.len(), 64, "the cache key should be a hex digest");
    assert!(
        cache_key.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "the cache key should be hex: {cache_key:?}"
    );
    let digest = volume_name
        .strip_prefix("tessik-cache-")
        .and_then(|rest| rest.strip_suffix("-0-node_modules"))
        .expect("the cache volume name should embed its key and cache directory");
    assert_eq!(
        digest, cache_key,
        "the volume name should embed the cache key"
    );

    let ended = contract.end(session.session_id).await;
    assert!(
        matches!(ended, Outcome::Ok { .. }),
        "session.end should answer ok, got {ended:?}"
    );
    let ended = session_data(&ended);
    assert_eq!(ended.state, SessionState::Ended);
    assert_eq!(ended.session_id, session.session_id);

    let after = contract.fake.invocations().expect("trace should parse");
    assert!(
        was_removed(&after, &["rm"], &container_name),
        "end should remove container {container_name}: {after:?}"
    );
    assert!(
        was_removed(&after, &["network", "rm"], network_name),
        "end should remove network {network_name}: {after:?}"
    );
    assert!(
        !was_removed(&after, &["volume", "rm"], &volume_name),
        "end must not remove the workspace cache volume {volume_name}: {after:?}"
    );
    assert!(
        container_records(&contract.fake).is_empty(),
        "end should leave no containers behind"
    );
    assert!(
        read_networks(&contract.fake).is_empty(),
        "end should leave no networks behind"
    );
    let volumes = read_volumes(&contract.fake);
    assert!(
        volumes.contains_key(&volume_name),
        "the workspace cache volume should survive session.end: {volumes:?}"
    );

    contract.shut_down().await;
}

#[tokio::test]
async fn missing_workspace_config_fails_before_any_runtime_command() {
    let contract = Contract::spawn().await;
    let workspace = Workspace::new().expect("an empty Workspace should be created");

    let outcome = contract.create(workspace.path(), None).await;
    let error = expect_error(&outcome, INVALID_CONFIG);
    let data = error
        .data
        .as_ref()
        .expect("invalid_config should carry structured detail");
    assert_eq!(
        data.get("field").and_then(Value::as_str),
        Some("tessik.toml"),
        "a missing config should be located at tessik.toml: {data:?}"
    );
    assert!(
        data.get("detail")
            .and_then(Value::as_str)
            .is_some_and(|detail| !detail.is_empty()),
        "invalid_config should explain itself: {data:?}"
    );
    assert!(
        contract
            .fake
            .invocations()
            .expect("trace should parse")
            .is_empty(),
        "config validation must run before the first runtime command"
    );

    contract.shut_down().await;
}

#[tokio::test]
async fn readiness_deadline_degrades_and_keeps_the_environment_for_end() {
    let contract = Contract::spawn().await;
    contract
        .fake
        .scenario(json!({"never_ready": ["web"]}))
        .expect("scenario should be written");
    let workspace = fixture_workspace();

    let outcome = contract.create(workspace.path(), None).await;
    assert!(
        matches!(outcome, Outcome::Degraded { .. }),
        "an expired readiness deadline should be degraded, got {outcome:?}"
    );
    let session = session_data(&outcome);
    assert_eq!(session.state, SessionState::Degraded);
    let web = service(&session, "web");
    assert_ne!(
        web.state,
        ServiceState::Ready,
        "a Service that never became ready must not report ready"
    );

    let invocations = contract.fake.invocations().expect("trace should parse");
    let network = network_create(&invocations);
    let network_name = network
        .last()
        .cloned()
        .expect("network create should name a network");
    let container = container_create(&invocations);
    let container_name = flag_value(container, "--name")
        .expect("container create should name its container")
        .to_owned();
    assert_eq!(
        container_records(&contract.fake),
        vec![format!("{container_name}.json")],
        "a degraded Session should retain its Environment"
    );

    let ended = contract.end(session.session_id).await;
    assert!(
        matches!(ended, Outcome::Ok { .. }),
        "ending a degraded Session should answer ok, got {ended:?}"
    );
    let ended = session_data(&ended);
    assert_eq!(ended.state, SessionState::Ended);

    let after = contract.fake.invocations().expect("trace should parse");
    assert!(
        was_removed(&after, &["rm"], &container_name),
        "end should remove the retained container {container_name}: {after:?}"
    );
    assert!(
        was_removed(&after, &["network", "rm"], &network_name),
        "end should remove the retained network {network_name}: {after:?}"
    );
    assert!(
        container_records(&contract.fake).is_empty(),
        "end should remove the retained Environment"
    );

    contract.shut_down().await;
}

#[tokio::test]
async fn setup_failure_reports_the_exit_and_tears_the_environment_down() {
    let contract = Contract::spawn().await;
    contract
        .fake
        .scenario(json!({
            "exec_failures": [{
                "match": ["npm", "ci"],
                "exit_code": 2,
                "stderr": "install exploded",
            }],
        }))
        .expect("scenario should be written");
    let workspace = fixture_workspace();

    let outcome = contract.create(workspace.path(), None).await;
    let error = expect_error(&outcome, SETUP_FAILED);
    let data = error
        .data
        .as_ref()
        .expect("setup_failed should carry structured detail");
    assert_eq!(
        data.get("exit_code").and_then(Value::as_i64),
        Some(2),
        "setup_failed should echo the setup exit code: {data:?}"
    );
    let stderr_tail = data
        .get("stderr_tail")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("setup_failed should carry stderr_tail: {data:?}"));
    assert!(
        stderr_tail.contains("install exploded"),
        "setup_failed should keep the failing stderr: {stderr_tail:?}"
    );
    assert!(
        data.get("session_id")
            .and_then(Value::as_str)
            .and_then(|id| id.parse::<SessionId>().ok())
            .is_some(),
        "setup_failed should carry a Session id: {data:?}"
    );
    let records = container_records(&contract.fake);
    assert!(
        records.is_empty(),
        "a failed setup should remove every container, found {records:?}"
    );

    contract.shut_down().await;
}

#[tokio::test]
async fn end_is_idempotent_for_a_known_and_an_unknown_session() {
    let contract = Contract::spawn().await;
    let workspace = fixture_workspace();
    let created = contract.create(workspace.path(), None).await;
    let session = session_data(&created);

    for attempt in 0..2 {
        let ended = contract.end(session.session_id).await;
        assert!(
            matches!(ended, Outcome::Ok { .. }),
            "end attempt {attempt} should answer ok, got {ended:?}"
        );
        let ended = session_data(&ended);
        assert_eq!(ended.state, SessionState::Ended);
        assert_eq!(ended.session_id, session.session_id);
    }

    let unknown = SessionId::new();
    let ended = contract.end(unknown).await;
    assert!(
        matches!(ended, Outcome::Ok { .. }),
        "ending an unknown Session should answer ok, got {ended:?}"
    );
    let ended = session_data(&ended);
    assert_eq!(ended.state, SessionState::Ended);
    assert_eq!(ended.session_id, unknown);
    assert!(
        ended.services.is_empty(),
        "an unknown Session has no Services: {ended:?}"
    );

    contract.shut_down().await;
}

#[tokio::test]
async fn two_sessions_get_their_own_network_and_endpoint() {
    let contract = Contract::spawn().await;
    let first_workspace = fixture_workspace();
    let second_workspace = fixture_workspace();

    let first = session_data(&contract.create(first_workspace.path(), Some("first")).await);
    let second = session_data(
        &contract
            .create(second_workspace.path(), Some("second"))
            .await,
    );

    assert_ne!(
        first.session_id, second.session_id,
        "each Session needs its own id"
    );
    let first_endpoint = service(&first, "web")
        .endpoint
        .clone()
        .expect("the first Session should publish an endpoint");
    let second_endpoint = service(&second, "web")
        .endpoint
        .clone()
        .expect("the second Session should publish an endpoint");
    assert_ne!(
        first_endpoint, second_endpoint,
        "each Session needs its own host endpoint"
    );
    assert_endpoint_reachable(&first_endpoint);
    assert_endpoint_reachable(&second_endpoint);

    let networks = read_networks(&contract.fake);
    assert_eq!(
        networks.len(),
        2,
        "each Session should get its own network: {networks:?}"
    );
    let labelled: BTreeSet<String> = networks
        .values()
        .filter_map(|network| {
            network
                .get("labels")
                .and_then(|labels| labels.get(SESSION_LABEL))
                .and_then(Value::as_str)
        })
        .map(str::to_owned)
        .collect();
    let expected: BTreeSet<String> = [first.session_id.to_string(), second.session_id.to_string()]
        .into_iter()
        .collect();
    assert_eq!(
        labelled, expected,
        "both Session ids should label exactly one network each: {networks:?}"
    );

    contract.shut_down().await;
}

#[tokio::test]
async fn a_long_create_does_not_block_another_request_on_the_same_connection() {
    let contract = Contract::spawn().await;
    // Every fake runtime invocation sleeps, so the Create spans many runtime
    // calls and stays in flight far longer than a probe needs.
    contract
        .fake
        .scenario(json!({"delay_ms": 100}))
        .expect("scenario should be written");
    let workspace = fixture_workspace();

    let workspace_path = workspace.path().to_path_buf();
    let creating_client = contract.client.clone();
    let create = tokio::spawn(async move {
        creating_client
            .request::<Value>(
                Method::SessionCreate,
                json!({"workspace": workspace_path.to_string_lossy()}),
            )
            .await
            .expect("session.create should answer with an envelope")
    });

    // Give the create time to reach the daemon (and the fake runtime) so the
    // probe below really overlaps a request that is already in flight.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !create.is_finished(),
        "the delayed create should still be in flight"
    );

    let probe = tokio::time::timeout(
        Duration::from_secs(1),
        contract
            .client
            .request::<Value>(Method::ToolsList, json!({})),
    )
    .await
    .expect("tools.list should answer within 1s while a create is in flight")
    .expect("tools.list should answer with an envelope");
    assert!(
        matches!(probe, Outcome::Ok { .. }),
        "tools.list should answer ok during a create, got {probe:?}"
    );
    assert!(
        !create.is_finished(),
        "tools.list should answer before the create finishes, not after it"
    );

    let created = tokio::time::timeout(Duration::from_secs(30), create)
        .await
        .expect("the create should finish")
        .expect("the create task should not panic");
    assert!(
        matches!(created, Outcome::Ok { .. }),
        "the create should still succeed, got {created:?}"
    );
    assert_eq!(session_data(&created).state, SessionState::Ready);

    contract.shut_down().await;
}

#[tokio::test]
async fn session_create_tool_requires_workspace_and_returns_the_contract_shape() {
    let contract = Contract::spawn().await;
    let workspace = fixture_workspace();

    let outcome = contract
        .client
        .request::<Value>(
            Method::ToolsCall,
            json!({
                "name": "session_create",
                "arguments": {"workspace": workspace.path().to_string_lossy()},
            }),
        )
        .await
        .expect("tools.call should answer with an envelope");
    assert!(
        matches!(outcome, Outcome::Ok { .. }),
        "the session_create tool should answer ok, got {outcome:?}"
    );
    let session = session_data(&outcome);
    assert_eq!(session.state, SessionState::Ready);
    assert_workspace_echo(&session, workspace.path());
    assert_eq!(service(&session, "web").state, ServiceState::Ready);

    let missing = contract
        .client
        .request::<Value>(
            Method::ToolsCall,
            json!({"name": "session_create", "arguments": {}}),
        )
        .await
        .expect_err("session_create without a workspace should fail on the protocol channel");
    assert_eq!(
        missing.code,
        ErrorCode::InvalidParams,
        "missing workspace should be invalid params: {missing:?}"
    );

    contract.shut_down().await;
}

#[tokio::test]
async fn second_session_with_unchanged_lockfile_skips_setup() {
    let contract = Contract::spawn().await;
    let workspace = fixture_workspace();
    workspace
        .write("package-lock.json", LOCKFILE_A)
        .expect("package-lock.json should be written");

    let first = session_data(&contract.create(workspace.path(), None).await);
    let first_trace = contract.fake.invocations().expect("trace should parse");
    assert_eq!(
        setup_executions(&first_trace).len(),
        1,
        "the first Session should run setup exactly once: {first_trace:?}"
    );
    let first_volume = single_cache_volume(&first_trace);

    let ended = contract.end(first.session_id).await;
    assert!(
        matches!(ended, Outcome::Ok { .. }),
        "the first Session should end cleanly, got {ended:?}"
    );

    contract.fake.clear_trace().expect("trace should clear");
    let second = session_data(&contract.create(workspace.path(), None).await);
    let second_trace = contract.fake.invocations().expect("trace should parse");
    assert!(
        setup_executions(&second_trace).is_empty(),
        "an unchanged lockfile should reuse the completed setup: {second_trace:?}"
    );
    assert_eq!(
        single_cache_volume(&second_trace),
        first_volume,
        "the cache volume is keyed by the Workspace, not by the Session"
    );
    assert_ne!(
        first.session_id, second.session_id,
        "each Session needs its own id"
    );

    let ended = contract.end(second.session_id).await;
    assert!(
        matches!(ended, Outcome::Ok { .. }),
        "the second Session should end cleanly, got {ended:?}"
    );

    contract.shut_down().await;
}

#[tokio::test]
async fn changed_lockfile_invalidates_and_reruns_setup() {
    let contract = Contract::spawn().await;
    let workspace = fixture_workspace();
    workspace
        .write("package-lock.json", LOCKFILE_A)
        .expect("package-lock.json should be written");

    let first = session_data(&contract.create(workspace.path(), None).await);
    let first_trace = contract.fake.invocations().expect("trace should parse");
    assert_eq!(
        setup_executions(&first_trace).len(),
        1,
        "the first Session should run setup exactly once: {first_trace:?}"
    );
    let first_volume = single_cache_volume(&first_trace);

    let ended = contract.end(first.session_id).await;
    assert!(
        matches!(ended, Outcome::Ok { .. }),
        "the first Session should end cleanly, got {ended:?}"
    );

    workspace
        .write("package-lock.json", LOCKFILE_B)
        .expect("package-lock.json should be rewritten");
    contract.fake.clear_trace().expect("trace should clear");
    let second = session_data(&contract.create(workspace.path(), None).await);
    let second_trace = contract.fake.invocations().expect("trace should parse");
    assert_eq!(
        setup_executions(&second_trace).len(),
        1,
        "a changed lockfile should rerun setup exactly once: {second_trace:?}"
    );
    assert_ne!(
        single_cache_volume(&second_trace),
        first_volume,
        "a changed lockfile should key a different cache volume"
    );

    let ended = contract.end(second.session_id).await;
    assert!(
        matches!(ended, Outcome::Ok { .. }),
        "the second Session should end cleanly, got {ended:?}"
    );

    contract.shut_down().await;
}

#[tokio::test]
async fn missing_lockfile_is_its_own_key() {
    let contract = Contract::spawn().await;
    let workspace = fixture_workspace();
    assert!(
        !workspace.exists("package-lock.json"),
        "the fixture should start without its declared lockfile"
    );

    let first = session_data(&contract.create(workspace.path(), None).await);
    let first_trace = contract.fake.invocations().expect("trace should parse");
    assert_eq!(
        setup_executions(&first_trace).len(),
        1,
        "a missing lockfile should still run setup once: {first_trace:?}"
    );
    let missing_volume = single_cache_volume(&first_trace);

    let ended = contract.end(first.session_id).await;
    assert!(
        matches!(ended, Outcome::Ok { .. }),
        "the first Session should end cleanly, got {ended:?}"
    );

    contract.fake.clear_trace().expect("trace should clear");
    let second = session_data(&contract.create(workspace.path(), None).await);
    let second_trace = contract.fake.invocations().expect("trace should parse");
    assert!(
        setup_executions(&second_trace).is_empty(),
        "an unchanged missing lockfile should reuse the completed setup: {second_trace:?}"
    );
    assert_eq!(
        single_cache_volume(&second_trace),
        missing_volume,
        "the missing-lockfile state should keep its own cache volume"
    );

    let ended = contract.end(second.session_id).await;
    assert!(
        matches!(ended, Outcome::Ok { .. }),
        "the second Session should end cleanly, got {ended:?}"
    );

    workspace
        .write("package-lock.json", LOCKFILE_A)
        .expect("package-lock.json should be written");
    contract.fake.clear_trace().expect("trace should clear");
    let third = session_data(&contract.create(workspace.path(), None).await);
    let third_trace = contract.fake.invocations().expect("trace should parse");
    assert_eq!(
        setup_executions(&third_trace).len(),
        1,
        "a newly present lockfile should rerun setup exactly once: {third_trace:?}"
    );
    assert_ne!(
        single_cache_volume(&third_trace),
        missing_volume,
        "a present lockfile should be a different key than a missing one"
    );

    let ended = contract.end(third.session_id).await;
    assert!(
        matches!(ended, Outcome::Ok { .. }),
        "the third Session should end cleanly, got {ended:?}"
    );

    contract.shut_down().await;
}

#[tokio::test]
async fn failed_setup_does_not_complete_the_cache() {
    let contract = Contract::spawn().await;
    contract
        .fake
        .scenario(json!({
            "exec_failures": [{
                "match": ["npm", "ci"],
                "exit_code": 2,
                "stderr": "install exploded",
            }],
        }))
        .expect("scenario should be written");
    let workspace = fixture_workspace();
    workspace
        .write("package-lock.json", LOCKFILE_A)
        .expect("package-lock.json should be written");

    let outcome = contract.create(workspace.path(), None).await;
    expect_error(&outcome, SETUP_FAILED);
    let volumes = read_volumes(&contract.fake);
    assert!(
        volumes.keys().any(|name| name.starts_with("tessik-cache-")),
        "the cache volume should survive the failed setup: {volumes:?}"
    );

    contract
        .fake
        .scenario(json!({}))
        .expect("scenario should reset");
    contract.fake.clear_trace().expect("trace should clear");
    let recovered = session_data(&contract.create(workspace.path(), None).await);
    let trace = contract.fake.invocations().expect("trace should parse");
    assert_eq!(
        setup_executions(&trace).len(),
        1,
        "a failed setup leaves no completion marker, so setup should rerun: {trace:?}"
    );

    let ended = contract.end(recovered.session_id).await;
    assert!(
        matches!(ended, Outcome::Ok { .. }),
        "the recovered Session should end cleanly, got {ended:?}"
    );

    contract.shut_down().await;
}

#[tokio::test]
async fn services_keep_declaration_order_from_create_through_end() {
    let contract = Contract::spawn().await;
    let workspace = ordered_fixture_workspace();

    let outcome = contract.create(workspace.path(), None).await;
    assert!(
        matches!(outcome, Outcome::Ok { .. }),
        "an ordered ready Session should be an ok envelope, got {outcome:?}"
    );
    let session = session_data(&outcome);
    let names: Vec<&str> = session
        .services
        .iter()
        .map(|service| service.name.as_str())
        .collect();
    assert_eq!(
        names,
        ["web", "db"],
        "published Services should keep their declaration order, not sort by name"
    );

    let web = service(&session, "web");
    assert_eq!(
        web.role,
        ServiceRole::App,
        "the first declared Service should publish as the app role"
    );
    assert_eq!(
        web.state,
        ServiceState::Ready,
        "the app Service should be ready before create answers"
    );
    let db = service(&session, "db");
    assert_eq!(
        db.role,
        ServiceRole::Backing,
        "the second declared Service should publish as the backing role"
    );
    assert_eq!(
        db.state,
        ServiceState::Ready,
        "the backing Service should be ready before create answers"
    );

    let ended = contract.end(session.session_id).await;
    assert!(
        matches!(ended, Outcome::Ok { .. }),
        "session.end should answer ok, got {ended:?}"
    );
    let ended = session_data(&ended);
    assert_eq!(
        ended.state,
        SessionState::Ended,
        "end should report the terminal Session state"
    );
    let names: Vec<&str> = ended
        .services
        .iter()
        .map(|service| service.name.as_str())
        .collect();
    assert_eq!(
        names,
        ["web", "db"],
        "ended Session data should keep the declaration order of its Services"
    );
    for name in ["web", "db"] {
        assert_eq!(
            service(&ended, name).state,
            ServiceState::Exited,
            "end should mark the {name} Service exited"
        );
    }

    contract.shut_down().await;
}
