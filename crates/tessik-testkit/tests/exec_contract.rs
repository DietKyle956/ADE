//! Black-box Contract tests for the `exec` Tool.
//!
//! Every test spawns the real `tessikd` binary pointed at the scripted fake
//! container runtime, then drives `tools.call` with name `exec` over a real
//! Unix socket. Nothing here reaches into daemon internals: the command, its
//! working directory, and its bounded output are observed only through the
//! Contract envelope and the fake runtime's public trace.

use std::ffi::OsString;
use std::time::Duration;

use serde_json::{Value, json};
use tessik_protocol::{
    Client, EXEC_FAILED, EXEC_TAIL_LIMIT, ExecData, INVALID_ARGUMENTS, Method, Outcome,
    SessionData, SessionId, SessionState, ToolError, UNKNOWN_SESSION,
};
use tessik_testkit::{
    DaemonPaths, FakeRuntime, Invocation, TestDaemon, TestDaemonConfig, Workspace,
};

/// Fixture Workspace: one app Service with a TCP readiness probe and a Setup
/// command that succeeds without touching the declared lockfile.
///
/// The Setup section declares a non-default `working_dir`, so `exec` without
/// an explicit directory proves the configured value is the default rather
/// than the built-in `/workspace` mount.
const FIXTURE: &str = r#"app_url = "http://127.0.0.1:3000"

[setup]
command = ["sh", "-c", "true"]
working_dir = "/workspace/app"
lockfiles = ["package-lock.json"]

[[services]]
name = "web"
role = "app"
command = ["sleep", "infinity"]
ports = [3000]
readiness = { tcp_port = 3000 }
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

    /// Sends `tools.call` with name `exec` and decodes the raw envelope.
    async fn exec(&self, session_id: SessionId, arguments: Value) -> Outcome<Value> {
        self.client
            .request::<Value>(
                Method::ToolsCall,
                json!({
                    "name": "exec",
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

/// Creates a Workspace carrying the fixture `tessik.toml`.
fn fixture_workspace() -> Workspace {
    let workspace = Workspace::new().expect("Workspace should be created");
    workspace
        .write("tessik.toml", FIXTURE)
        .expect("tessik.toml should be written");
    workspace
}

/// Creates the one ready Session a test drives `exec` against.
async fn create_session(contract: &Contract, workspace: &Workspace) -> SessionData {
    let outcome = contract.create(workspace).await;
    let data = match outcome {
        Outcome::Ok { data } => data,
        Outcome::Degraded { data } => data,
        Outcome::Error { error } => panic!("session.create should succeed, got {error:?}"),
    };
    let session: SessionData = serde_json::from_value(data).expect("Session result should decode");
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

/// Decodes the data of an `ok` envelope as an `exec` result.
fn exec_data(outcome: &Outcome<Value>) -> ExecData {
    match outcome {
        Outcome::Ok { data } => {
            serde_json::from_value(data.clone()).expect("exec result data should decode")
        }
        Outcome::Degraded { data } => {
            panic!("exec completed, so it should be ok rather than degraded: {data:?}")
        }
        Outcome::Error { error } => panic!("expected an exec result, got {error:?}"),
    }
}

/// Returns every traced `exec` invocation, oldest first.
fn exec_invocations(invocations: &[Invocation]) -> Vec<&[String]> {
    invocations
        .iter()
        .map(|invocation| invocation.argv.as_slice())
        .filter(|argv| {
            argv.first()
                .is_some_and(|argument| argument.as_str() == "exec")
        })
        .collect()
}

/// Returns the single traced `exec` invocation, failing on none or several.
fn single_exec(invocations: &[Invocation]) -> &[String] {
    let matches = exec_invocations(invocations);
    assert_eq!(
        matches.len(),
        1,
        "expected exactly one traced exec invocation: {matches:?}"
    );
    matches[0]
}

/// Builds a stream of exactly 5000 bytes ending in `tail`.
fn padded_stream(tail: &str) -> String {
    let mut text = "x".repeat(5000 - tail.len());
    text.push_str(tail);
    text
}

/// Asserts `stream` is the bounded tail of a 5000-byte stream ending in `tail`.
fn assert_bounded_tail(stream: &str, tail: &str) {
    let marker = "[truncated 904 bytes]\n";
    assert!(
        stream.starts_with(marker),
        "a clipped stream should carry the truncation marker: {stream:?}"
    );
    let kept = &stream[marker.len()..];
    assert_eq!(
        kept.len(),
        EXEC_TAIL_LIMIT,
        "the kept tail should be the final {EXEC_TAIL_LIMIT} bytes"
    );
    assert!(
        kept.ends_with(tail),
        "the kept tail should end with the stream's final bytes: {kept:?}"
    );
    assert_eq!(
        stream.len(),
        marker.len() + EXEC_TAIL_LIMIT,
        "a bounded stream should be the tail plus its marker"
    );
}

#[tokio::test]
async fn exec_captures_output_in_the_default_working_dir() {
    let contract = Contract::spawn().await;
    let workspace = fixture_workspace();
    let session = create_session(&contract, &workspace).await;

    contract
        .fake
        .scenario(json!({
            "exec_failures": [{
                "match": ["printf"],
                "exit_code": 0,
                "stdout": "hello stdout\n",
                "stderr": "hello stderr\n"
            }]
        }))
        .expect("scenario should be written");
    contract.fake.clear_trace().expect("trace should clear");

    let outcome = contract
        .exec(
            session.session_id,
            json!({"command": "printf", "args": ["hello stdout\n"]}),
        )
        .await;
    let data = exec_data(&outcome);
    assert_eq!(
        data,
        ExecData {
            exit_code: 0,
            stdout: "hello stdout\n".to_owned(),
            stderr: "hello stderr\n".to_owned(),
        }
    );

    let invocations = contract.fake.invocations().expect("trace should parse");
    let argv = single_exec(&invocations);
    let container = format!("tessik-{}-web", session.session_id);
    assert_eq!(
        argv,
        [
            "exec",
            "-w",
            "/workspace/app",
            container.as_str(),
            "printf",
            "hello stdout\n"
        ],
        "exec should run in the setup working dir inside the app container"
    );

    end_session(&contract, &session).await;
    contract.shut_down().await;
}

#[tokio::test]
async fn exec_honours_an_explicit_working_dir() {
    let contract = Contract::spawn().await;
    let workspace = fixture_workspace();
    let session = create_session(&contract, &workspace).await;
    contract.fake.clear_trace().expect("trace should clear");

    let outcome = contract
        .exec(
            session.session_id,
            json!({"command": "true", "working_dir": "/workspace/src"}),
        )
        .await;
    let data = exec_data(&outcome);
    assert_eq!(data.exit_code, 0);
    assert_eq!(data.stdout, "");
    assert_eq!(data.stderr, "");

    let invocations = contract.fake.invocations().expect("trace should parse");
    let argv = single_exec(&invocations);
    let container = format!("tessik-{}-web", session.session_id);
    assert_eq!(
        argv,
        ["exec", "-w", "/workspace/src", container.as_str(), "true"],
        "the explicit working dir should follow -w in the traced argv"
    );

    end_session(&contract, &session).await;
    contract.shut_down().await;
}

#[tokio::test]
async fn exec_reports_a_nonzero_exit_as_ok_data() {
    let contract = Contract::spawn().await;
    let workspace = fixture_workspace();
    let session = create_session(&contract, &workspace).await;

    contract
        .fake
        .scenario(json!({
            "exec_failures": [{
                "match": ["sh", "-c", "exit 7"],
                "exit_code": 7,
                "stdout": "seven out\n",
                "stderr": "seven err\n"
            }]
        }))
        .expect("scenario should be written");

    let outcome = contract
        .exec(
            session.session_id,
            json!({"command": "sh", "args": ["-c", "exit 7"]}),
        )
        .await;
    let data = exec_data(&outcome);
    assert_eq!(data.exit_code, 7);
    assert_eq!(data.stdout, "seven out\n");
    assert_eq!(data.stderr, "seven err\n");

    end_session(&contract, &session).await;
    contract.shut_down().await;
}

#[tokio::test]
async fn exec_returns_bounded_tails_of_both_streams() {
    let contract = Contract::spawn().await;
    let workspace = fixture_workspace();
    let session = create_session(&contract, &workspace).await;

    let stdout_text = padded_stream("STDOUT-END");
    let stderr_text = padded_stream("STDERR-END");
    assert_eq!(stdout_text.len(), 5000);
    assert_eq!(stderr_text.len(), 5000);
    contract
        .fake
        .scenario(json!({
            "exec_failures": [{
                "match": ["chatty"],
                "exit_code": 0,
                "stdout": stdout_text,
                "stderr": stderr_text
            }]
        }))
        .expect("scenario should be written");

    let outcome = contract
        .exec(session.session_id, json!({"command": "chatty"}))
        .await;
    let data = exec_data(&outcome);
    assert_eq!(data.exit_code, 0);
    assert_bounded_tail(&data.stdout, "STDOUT-END");
    assert_bounded_tail(&data.stderr, "STDERR-END");

    end_session(&contract, &session).await;
    contract.shut_down().await;
}

#[tokio::test]
async fn exec_rejects_malformed_arguments_before_the_runtime() {
    let contract = Contract::spawn().await;
    let workspace = fixture_workspace();
    let session = create_session(&contract, &workspace).await;
    contract.fake.clear_trace().expect("trace should clear");

    let cases = [
        (json!({"bogus": true, "command": "true"}), "bogus"),
        (json!({}), "command"),
        (json!({"command": 7}), "command"),
        (json!({"command": "true", "args": "nope"}), "args"),
        (json!({"command": "true", "working_dir": 5}), "working_dir"),
        (json!({"command": "true", "timeout_ms": 0}), "timeout_ms"),
    ];
    for (arguments, argument) in cases {
        let outcome = contract.exec(session.session_id, arguments.clone()).await;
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
        assert!(
            error.message.contains(argument),
            "the message should name `{argument}`: {error:?}"
        );
    }

    let invocations = contract.fake.invocations().expect("trace should parse");
    assert!(
        exec_invocations(&invocations).is_empty(),
        "malformed arguments must never reach the runtime: {invocations:?}"
    );

    end_session(&contract, &session).await;
    contract.shut_down().await;
}

#[tokio::test]
async fn exec_reports_an_unknown_session() {
    let contract = Contract::spawn().await;
    let unknown: SessionId = "00000000-0000-4000-8000-000000000001"
        .parse()
        .expect("literal should be a UUID");

    let outcome = contract.exec(unknown, json!({"command": "true"})).await;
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

#[tokio::test]
async fn exec_reports_a_missing_app_container() {
    let contract = Contract::spawn().await;
    let workspace = fixture_workspace();
    let session = create_session(&contract, &workspace).await;
    let container = format!("tessik-{}-web", session.session_id);

    let removed = contract
        .fake
        .run(&["rm", "-f", container.as_str()])
        .expect("fake runtime should run");
    assert!(
        removed.status.success(),
        "removing the app container should succeed: {removed:?}"
    );

    let outcome = contract
        .exec(session.session_id, json!({"command": "true"}))
        .await;
    let error = expect_error(&outcome, EXEC_FAILED);
    let data = error
        .data
        .as_ref()
        .unwrap_or_else(|| panic!("exec_failed should carry data: {error:?}"));
    assert_eq!(
        data.get("session_id").and_then(Value::as_str),
        Some(session.session_id.to_string().as_str()),
        "exec_failed should name the Session: {error:?}"
    );
    let detail = data
        .get("detail")
        .and_then(Value::as_str)
        .expect("exec_failed should carry a detail");
    assert!(
        !detail.is_empty(),
        "exec_failed should explain why the command could not run: {error:?}"
    );

    end_session(&contract, &session).await;
    contract.shut_down().await;
}

#[tokio::test]
async fn exec_reports_a_deadline_and_stays_bounded() {
    let contract = Contract::spawn().await;
    let workspace = fixture_workspace();
    let session = create_session(&contract, &workspace).await;

    contract
        .fake
        .scenario(json!({"delay_ms": 300}))
        .expect("scenario should be written");

    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        contract.exec(
            session.session_id,
            json!({"command": "slow", "timeout_ms": 50}),
        ),
    )
    .await
    .expect("an exec deadline must not outlive the test");
    let error = expect_error(&outcome, EXEC_FAILED);
    let data = error
        .data
        .as_ref()
        .unwrap_or_else(|| panic!("exec_failed should carry data: {error:?}"));
    assert_eq!(
        data.get("session_id").and_then(Value::as_str),
        Some(session.session_id.to_string().as_str()),
        "exec_failed should name the Session: {error:?}"
    );
    let detail = data
        .get("detail")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("exec_failed should carry a detail: {error:?}"));
    assert!(
        detail.to_lowercase().contains("deadline"),
        "the detail should name the deadline: {error:?}"
    );

    contract
        .fake
        .scenario(json!({}))
        .expect("scenario should reset");
    end_session(&contract, &session).await;
    contract.shut_down().await;
}
