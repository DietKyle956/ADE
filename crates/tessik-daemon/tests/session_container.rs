//! Real-container test for session provisioning, teardown, setup caching, and
//! crash supervision.
//!
//! Three Sessions run against one daemon and one Workspace: the first runs the
//! setup command, the second (same lockfile) skips it, and the third (changed
//! lockfile) runs it again. A fourth test kills the app container and requires
//! the supervisor to restart it. A fifth proves `exec` runs in the app
//! container: `pwd` reports the setup working directory, and a nonzero command
//! still answers `ok` with its exit status and both stream tails. Marked
//! `#[ignore]` because it needs a live Podman or Docker: the ordinary
//! workspace test run skips it, and CI's Docker job runs it with
//! `cargo test --workspace --all-targets -- --ignored container_`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use tessik_daemon::runtime::{SESSION_LABEL, WORKSPACE_LABEL};
use tessik_protocol::{
    Client, ExecData, LOG_TAIL_LIMIT, Method, Outcome, ServiceRole, ServiceState, ServiceStatus,
    SessionCreateParams, SessionData, SessionEndParams, SessionId, SessionState,
};
use tessik_testkit::{DaemonPaths, TestDaemon, TestDaemonConfig, Workspace};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Fixture Workspace: only the pinned `APP_IMAGE` runs the app Service.
///
/// Setup prints a marker into the captured app log and appends a line to a
/// file inside the Workspace, so the test can tell a real run from a skip.
const WORKSPACE_CONFIG: &str = r#"app_url = "http://127.0.0.1:3000"

[setup]
command = ["sh", "-c", "echo tessik-setup-ran; echo ran >> /workspace/setup-runs.txt"]
lockfiles = ["package-lock.json"]
cache_dirs = ["/workspace/cache"]

[[services]]
name = "web"
role = "app"
command = ["node", "-e", "require('http').createServer((q,s)=>s.end('ok')).listen(3000,'0.0.0.0')"]
ports = [3000]
readiness = { tcp_port = 3000 }
"#;

/// Line setup appends to its run counter inside the Workspace.
const SETUP_RUNS_FILE: &str = "setup-runs.txt";
/// Marker setup writes to the app log; a skipped setup leaves it out.
const SETUP_MARKER: &str = "tessik-setup-ran";
/// Service whose captured log holds the setup output.
const APP_SERVICE: &str = "web";
/// Lockfile the setup cache key hashes.
const LOCKFILE: &str = "package-lock.json";
/// Lockfile contents for the first and second Session.
const LOCKFILE_CONTENTS: &str = "{\"lockfileVersion\":3}\n";
/// Lockfile contents that must invalidate the cached setup result.
const LOCKFILE_CONTENTS_CHANGED: &str = "{\"lockfileVersion\":3,\"packages\":{}}\n";

/// Fixture Workspace whose app Service declares an HTTP health probe.
///
/// The probe hits `/`, which the node app answers with `ok`, so the daemon
/// treats a killed app as unhealthy and restarts it. Setup runs once to mirror
/// the provisioning fixture; supervision is what this test exercises.
const SUPERVISED_WORKSPACE_CONFIG: &str = r#"app_url = "http://127.0.0.1:3000"

[setup]
command = ["sh", "-c", "echo tessik-setup-ran; echo ran >> /workspace/setup-runs.txt"]
lockfiles = ["package-lock.json"]
cache_dirs = ["/workspace/cache"]

[[services]]
name = "web"
role = "app"
command = ["node", "-e", "require('http').createServer((q,s)=>s.end('ok')).listen(3000,'0.0.0.0')"]
ports = [3000]
readiness = { tcp_port = 3000 }
health = { interval_seconds = 1, http_path = "/" }
"#;

#[tokio::test]
#[ignore = "requires container runtime"]
async fn container_setup_cache_skips_unchanged_lockfiles_and_reruns_after_change() {
    let workspace = Workspace::new().expect("create fixture Workspace");
    workspace
        .write("tessik.toml", WORKSPACE_CONFIG)
        .expect("write tessik.toml");
    workspace
        .write(LOCKFILE, LOCKFILE_CONTENTS)
        .expect("write package-lock.json");
    allow_container_writes(&workspace);
    let workspace_path = workspace
        .path()
        .to_str()
        .expect("Workspace path is UTF-8")
        .to_owned();
    // The daemon keys the cache by the canonical path, so cleanup must too.
    let canonical_workspace = std::fs::canonicalize(workspace.path())
        .expect("canonicalize the fixture Workspace")
        .to_str()
        .expect("canonical Workspace path is UTF-8")
        .to_owned();

    // Pin the daemon to the engine the test uses: detection inside the
    // daemon's cleared environment can otherwise choose a different engine.
    let engine = resolve_engine();
    let daemon = TestDaemon::spawn_with(TestDaemonConfig {
        paths: DaemonPaths::Flags,
        daemon_binary: None,
        cli_binary: None,
        env: vec![
            (
                OsString::from("PATH"),
                std::env::var_os("PATH").unwrap_or_default(),
            ),
            (OsString::from("TESSIK_RUNTIME"), OsString::from(&engine)),
        ],
    })
    .await
    .expect("spawn tessikd");

    // `session.create` may pull an image and wait out the readiness deadline
    // (180 s by default), far beyond the client's 30 s request deadline.
    let client = Client::connect(daemon.socket_path())
        .await
        .expect("connect typed client")
        .with_timeout(Duration::from_secs(300));

    let runs_file = workspace.path().join(SETUP_RUNS_FILE);

    // Session 1: a cold cache runs setup and records the result.
    let first = create_ready_session(&client, &workspace_path).await;
    assert_eq!(first.workspace.as_deref(), Some(workspace_path.as_str()));
    let first_app = assert_ready_app(&first);
    assert!(
        !first_app.log_tail.is_empty(),
        "ready Service reports an empty log tail"
    );
    assert!(
        first_app.log_tail.len() <= LOG_TAIL_LIMIT,
        "log tail is {} bytes, above the {LOG_TAIL_LIMIT}-byte limit",
        first_app.log_tail.len()
    );
    let first_endpoint = first_app
        .endpoint
        .as_deref()
        .expect("a ready published Service reports its endpoint")
        .to_owned();
    let body = http_get_body(&first_endpoint).await;
    assert!(
        body.contains("ok"),
        "fixture app did not answer `ok` at {first_endpoint}: {body:?}"
    );
    let first_log = session_log_path(&daemon, first.session_id);
    let log = wait_for_log(&first_log, SETUP_MARKER).await;
    assert!(
        log.contains(SETUP_MARKER),
        "setup output missing from {}: {log:?}",
        first_log.display()
    );
    assert_eq!(
        count_lines(&runs_file),
        1,
        "setup should have run exactly once on a cold cache; {}",
        runs_file.display()
    );
    end_session(&client, first.session_id).await;
    assert_no_labelled_resources(&engine, first.session_id);

    // Session 2: the unchanged lockfile hits the cache, so setup is skipped.
    let second = create_ready_session(&client, &workspace_path).await;
    assert_ready_app(&second);
    assert_eq!(
        count_lines(&runs_file),
        1,
        "a cached setup must not run again; {}",
        runs_file.display()
    );
    let second_log = read_session_log(&session_log_path(&daemon, second.session_id));
    assert!(
        !second_log.contains(SETUP_MARKER),
        "cached Session's log holds setup output: {second_log:?}"
    );
    end_session(&client, second.session_id).await;

    // Session 3: the changed lockfile changes the key, so setup runs again.
    workspace
        .write(LOCKFILE, LOCKFILE_CONTENTS_CHANGED)
        .expect("rewrite package-lock.json");
    let third = create_ready_session(&client, &workspace_path).await;
    assert_ready_app(&third);
    let third_log = session_log_path(&daemon, third.session_id);
    let log = wait_for_log(&third_log, SETUP_MARKER).await;
    assert!(
        log.contains(SETUP_MARKER),
        "setup did not rerun after the lockfile changed; {}: {log:?}",
        third_log.display()
    );
    assert_eq!(
        count_lines(&runs_file),
        2,
        "setup should have run a second time; {}",
        runs_file.display()
    );
    end_session(&client, third.session_id).await;

    // Cache volumes outlive Sessions by design, so the test owns their removal.
    remove_workspace_cache_volumes(&engine, &canonical_workspace);

    client.close().await;
    daemon.shutdown().await.expect("shut tessikd down");
}

#[tokio::test]
#[ignore = "requires container runtime"]
async fn container_supervisor_restarts_a_killed_app() {
    let workspace = Workspace::new().expect("create fixture Workspace");
    workspace
        .write("tessik.toml", SUPERVISED_WORKSPACE_CONFIG)
        .expect("write tessik.toml");
    workspace
        .write(LOCKFILE, LOCKFILE_CONTENTS)
        .expect("write package-lock.json");
    allow_container_writes(&workspace);
    let workspace_path = workspace
        .path()
        .to_str()
        .expect("Workspace path is UTF-8")
        .to_owned();
    // The daemon keys the cache by the canonical path, so cleanup must too.
    let canonical_workspace = std::fs::canonicalize(workspace.path())
        .expect("canonicalize the fixture Workspace")
        .to_str()
        .expect("canonical Workspace path is UTF-8")
        .to_owned();

    // Pin the daemon to the engine the test uses: detection inside the
    // daemon's cleared environment can otherwise choose a different engine.
    // A short health interval keeps the post-kill sample prompt.
    let engine = resolve_engine();
    let daemon = TestDaemon::spawn_with(TestDaemonConfig {
        paths: DaemonPaths::Flags,
        daemon_binary: None,
        cli_binary: None,
        env: vec![
            (
                OsString::from("PATH"),
                std::env::var_os("PATH").unwrap_or_default(),
            ),
            (OsString::from("TESSIK_RUNTIME"), OsString::from(&engine)),
            (
                OsString::from("TESSIK_HEALTH_INTERVAL_MS"),
                OsString::from("200"),
            ),
        ],
    })
    .await
    .expect("spawn tessikd");

    // `session.create` may pull an image and wait out the readiness deadline
    // (180 s by default), far beyond the client's 30 s request deadline.
    let client = Client::connect(daemon.socket_path())
        .await
        .expect("connect typed client")
        .with_timeout(Duration::from_secs(300));

    let session = create_ready_session(&client, &workspace_path).await;
    assert_ready_app(&session);

    // Killing the app process forces the supervisor to restart it. Observe the
    // stop first: the restart backoff starts at 1 s, so the container cannot
    // come back up between the kill and the first stop sample.
    let container = app_container_name(&engine, session.session_id);
    kill_container(&engine, &container);
    wait_for_container_state(
        &engine,
        &container,
        false,
        Duration::from_secs(10),
        "the kill to stop the app",
    )
    .await;
    wait_for_container_state(
        &engine,
        &container,
        true,
        Duration::from_secs(20),
        "the supervisor restart",
    )
    .await;

    let ended = end_session(&client, session.session_id).await;
    let web = ended
        .services
        .iter()
        .find(|service| service.name == APP_SERVICE)
        .unwrap_or_else(|| panic!("session end result carries no `{APP_SERVICE}` Service"));
    assert!(
        web.restart_count >= 1,
        "supervisor did not restart the killed `{APP_SERVICE}` Service: {web:?}"
    );

    // Cache volumes outlive Sessions by design, so the test owns their removal.
    remove_workspace_cache_volumes(&engine, &canonical_workspace);

    client.close().await;
    daemon.shutdown().await.expect("shut tessikd down");
}

#[tokio::test]
#[ignore = "requires container runtime"]
async fn container_exec_returns_stdout_stderr_and_exit_code() {
    let workspace = Workspace::new().expect("create fixture Workspace");
    workspace
        .write("tessik.toml", WORKSPACE_CONFIG)
        .expect("write tessik.toml");
    workspace
        .write(LOCKFILE, LOCKFILE_CONTENTS)
        .expect("write package-lock.json");
    allow_container_writes(&workspace);
    let workspace_path = workspace
        .path()
        .to_str()
        .expect("Workspace path is UTF-8")
        .to_owned();
    // The daemon keys the cache by the canonical path, so cleanup must too.
    let canonical_workspace = std::fs::canonicalize(workspace.path())
        .expect("canonicalize the fixture Workspace")
        .to_str()
        .expect("canonical Workspace path is UTF-8")
        .to_owned();

    // Pin the daemon to the engine the test uses: detection inside the
    // daemon's cleared environment can otherwise choose a different engine.
    let engine = resolve_engine();
    let daemon = TestDaemon::spawn_with(TestDaemonConfig {
        paths: DaemonPaths::Flags,
        daemon_binary: None,
        cli_binary: None,
        env: vec![
            (
                OsString::from("PATH"),
                std::env::var_os("PATH").unwrap_or_default(),
            ),
            (OsString::from("TESSIK_RUNTIME"), OsString::from(&engine)),
        ],
    })
    .await
    .expect("spawn tessikd");

    // `session.create` may pull an image and wait out the readiness deadline
    // (180 s by default), far beyond the client's 30 s request deadline.
    let client = Client::connect(daemon.socket_path())
        .await
        .expect("connect typed client")
        .with_timeout(Duration::from_secs(300));

    let session = create_ready_session(&client, &workspace_path).await;

    // Without a `working_dir` argument, `exec` runs in the setup working
    // directory, which the fixture config leaves at the `/workspace` default.
    let pwd: Outcome<ExecData> = client
        .request(
            Method::ToolsCall,
            serde_json::json!({
                "name": "exec",
                "session_id": session.session_id,
                "arguments": {"command": "pwd"},
            }),
        )
        .await
        .expect("tools.call exec response");
    let pwd = pwd.into_data().unwrap_or_else(|error| {
        panic!(
            "exec `pwd` failed: {}: {}\n{:?}",
            error.code, error.message, error.data
        )
    });
    assert_eq!(pwd.exit_code, 0, "`pwd` exited nonzero: {pwd:?}");
    assert_eq!(
        pwd.stdout, "/workspace\n",
        "exec did not default to the setup working dir: {pwd:?}"
    );
    assert_eq!(pwd.stderr, "", "`pwd` wrote to stderr: {pwd:?}");

    // A nonzero exit is the command's result, not a daemon failure: the call
    // still answers `ok` and carries both stream tails and the exit status.
    let failure: Outcome<ExecData> = client
        .request(
            Method::ToolsCall,
            serde_json::json!({
                "name": "exec",
                "session_id": session.session_id,
                "arguments": {
                    "command": "sh",
                    "args": ["-c", "printf out; printf err >&2; exit 7"],
                },
            }),
        )
        .await
        .expect("tools.call exec response");
    let failure = failure.into_data().unwrap_or_else(|error| {
        panic!(
            "exec of a nonzero command failed: {}: {}\n{:?}",
            error.code, error.message, error.data
        )
    });
    assert_eq!(
        failure.exit_code, 7,
        "exec did not report the command exit status: {failure:?}"
    );
    assert_eq!(
        failure.stdout, "out",
        "exec stdout is not the command output: {failure:?}"
    );
    assert_eq!(
        failure.stderr, "err",
        "exec stderr is not the command output: {failure:?}"
    );

    end_session(&client, session.session_id).await;

    // Cache volumes outlive Sessions by design, so the test owns their removal.
    remove_workspace_cache_volumes(&engine, &canonical_workspace);

    client.close().await;
    daemon.shutdown().await.expect("shut tessikd down");
}

#[tokio::test]
#[ignore = "requires container runtime"]
async fn container_restart_app_after_lockfile_change_reruns_setup_and_becomes_ready() {
    let workspace = Workspace::new().expect("create fixture Workspace");
    workspace
        .write("tessik.toml", WORKSPACE_CONFIG)
        .expect("write tessik.toml");
    workspace
        .write(LOCKFILE, LOCKFILE_CONTENTS)
        .expect("write package-lock.json");
    allow_container_writes(&workspace);
    let workspace_path = workspace
        .path()
        .to_str()
        .expect("Workspace path is UTF-8")
        .to_owned();
    // The daemon keys the cache by the canonical path, so cleanup must too.
    let canonical_workspace = std::fs::canonicalize(workspace.path())
        .expect("canonicalize the fixture Workspace")
        .to_str()
        .expect("canonical Workspace path is UTF-8")
        .to_owned();

    // Pin the daemon to the engine the test uses: detection inside the
    // daemon's cleared environment can otherwise choose a different engine.
    let engine = resolve_engine();
    let daemon = TestDaemon::spawn_with(TestDaemonConfig {
        paths: DaemonPaths::Flags,
        daemon_binary: None,
        cli_binary: None,
        env: vec![
            (
                OsString::from("PATH"),
                std::env::var_os("PATH").unwrap_or_default(),
            ),
            (OsString::from("TESSIK_RUNTIME"), OsString::from(&engine)),
        ],
    })
    .await
    .expect("spawn tessikd");

    // `session.create` may pull an image and wait out the readiness deadline
    // (180 s by default), far beyond the client's 30 s request deadline, and
    // the restart below re-provisions the app container inside one request.
    let client = Client::connect(daemon.socket_path())
        .await
        .expect("connect typed client")
        .with_timeout(Duration::from_secs(300));

    let session = create_ready_session(&client, &workspace_path).await;
    assert_ready_app(&session);

    let runs_file = workspace.path().join(SETUP_RUNS_FILE);
    assert_eq!(
        count_lines(&runs_file),
        1,
        "setup should have run exactly once on a cold cache; {}",
        runs_file.display()
    );

    // A changed lockfile changes the setup cache key, so restarting the app
    // Service must re-provision its container with the new cache volumes and
    // rerun setup before readiness reports it satisfied.
    workspace
        .write(LOCKFILE, LOCKFILE_CONTENTS_CHANGED)
        .expect("rewrite package-lock.json");
    let restarted: Outcome<ServiceStatus> = client
        .request(
            Method::ToolsCall,
            serde_json::json!({
                "name": "service_restart",
                "session_id": session.session_id,
                "arguments": {"service": APP_SERVICE},
            }),
        )
        .await
        .expect("tools.call service_restart response");
    let restarted = restarted.into_data().unwrap_or_else(|error| {
        panic!(
            "service_restart of `{APP_SERVICE}` failed: {}: {}\n{:?}",
            error.code, error.message, error.data
        )
    });
    assert_eq!(
        restarted.name, APP_SERVICE,
        "service_restart reported a different Service: {restarted:?}"
    );
    assert_eq!(
        restarted.state,
        ServiceState::Ready,
        "restarted Service is not ready: {restarted:?}"
    );
    assert_eq!(
        count_lines(&runs_file),
        2,
        "setup should have rerun after the lockfile changed; {}",
        runs_file.display()
    );
    let restarted_log = session_log_path(&daemon, session.session_id);
    let log = wait_for_log(&restarted_log, SETUP_MARKER).await;
    assert!(
        log.contains(SETUP_MARKER),
        "setup output missing after the restart; {}: {log:?}",
        restarted_log.display()
    );

    end_session(&client, session.session_id).await;

    // Cache volumes outlive Sessions by design, so the test owns their removal.
    remove_workspace_cache_volumes(&engine, &canonical_workspace);

    client.close().await;
    daemon.shutdown().await.expect("shut tessikd down");
}

/// Lets the container's unprivileged user write inside the fixture Workspace.
///
/// The app image runs as a non-root user while the temp directory is owned by
/// the test's user with `0700`, so the setup command's write would be denied.
/// Only the Workspace root needs to be writable: the setup command creates its
/// run counter there, and every other fixture file is world-readable.
#[cfg(unix)]
fn allow_container_writes(workspace: &Workspace) {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(workspace.path(), std::fs::Permissions::from_mode(0o777))
        .expect("make the fixture Workspace writable by the container user");
}

/// Container tests only run on Unix hosts; elsewhere this is a no-op.
#[cfg(not(unix))]
fn allow_container_writes(_workspace: &Workspace) {}

/// Creates one Session and requires it to reach `ready`.
///
/// A failed create or a Session that does not become ready fails loudly with
/// the wire error or the per-Service state that explains why.
async fn create_ready_session(client: &Client, workspace: &str) -> SessionData {
    let params = serde_json::to_value(SessionCreateParams {
        workspace: workspace.to_owned(),
        name: None,
    })
    .expect("serialize session.create params");
    let outcome: Outcome<SessionData> = client
        .request(Method::SessionCreate, params)
        .await
        .expect("session.create response");
    let session = outcome.into_data().unwrap_or_else(|error| {
        panic!(
            "session.create failed: {}: {}\n{:?}",
            error.code, error.message, error.data
        )
    });
    assert_eq!(
        session.state,
        SessionState::Ready,
        "session.create did not reach ready: {:?}",
        session.services
    );
    session
}

/// Ends one Session and returns the daemon's final Session data.
///
/// The daemon must report the Session ended; the returned data carries the
/// per-Service supervision state the tests assert on.
async fn end_session(client: &Client, session_id: SessionId) -> SessionData {
    let params = serde_json::to_value(SessionEndParams { session_id })
        .expect("serialize session.end params");
    let ended: Outcome<SessionData> = client
        .request(Method::SessionEnd, params)
        .await
        .expect("session.end response");
    let ended = ended
        .into_data()
        .unwrap_or_else(|error| panic!("session.end failed: {}: {}", error.code, error.message));
    assert_eq!(ended.state, SessionState::Ended);
    assert_eq!(ended.session_id, session_id);
    ended
}

/// Asserts the Session's app Service is ready and returns it.
///
/// The log tail is only required where setup ran: a Session that skips setup
/// serves a silent app, which legitimately reports an empty tail.
fn assert_ready_app(session: &SessionData) -> &ServiceStatus {
    let web = session
        .services
        .iter()
        .find(|service| service.name == APP_SERVICE)
        .unwrap_or_else(|| panic!("session result carries no `{APP_SERVICE}` Service"));
    assert_eq!(web.role, ServiceRole::App);
    assert_eq!(web.state, ServiceState::Ready);
    let endpoint = web
        .endpoint
        .as_deref()
        .expect("a ready published Service reports its endpoint");
    assert!(!endpoint.is_empty(), "Service endpoint is empty");
    web
}

/// Returns the engine name of the Session's app container.
///
/// Names are `tessik-<session id>-<service>`; the suffix filter also skips the
/// exited setup container that carries the same Session label.
fn app_container_name(engine: &str, session_id: SessionId) -> String {
    let filter = format!("label={SESSION_LABEL}={session_id}");
    let output = Command::new(engine)
        .args(["ps", "-a", "--filter"])
        .arg(&filter)
        .args(["--format", "{{.Names}}"])
        .output()
        .unwrap_or_else(|error| panic!("failed to run `{engine} ps`: {error}"));
    assert!(
        output.status.success(),
        "`{engine} ps -a {filter}` failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let listing = String::from_utf8_lossy(&output.stdout);
    let suffix = format!("-{APP_SERVICE}");
    listing
        .lines()
        .map(str::trim)
        .find(|name| name.ends_with(&suffix))
        .unwrap_or_else(|| {
            panic!("engine lists no `{APP_SERVICE}` container for session {session_id}:\n{listing}")
        })
        .to_owned()
}

/// Kills one container through the engine so the supervisor sees an exit.
fn kill_container(engine: &str, container: &str) {
    let output = Command::new(engine)
        .arg("kill")
        .arg(container)
        .output()
        .unwrap_or_else(|error| panic!("failed to run `{engine} kill {container}`: {error}"));
    assert!(
        output.status.success(),
        "`{engine} kill {container}` failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Reports whether the engine sees `container` running.
fn container_is_running(engine: &str, container: &str) -> bool {
    let output = Command::new(engine)
        .args(["inspect", "-f", "{{.State.Running}}"])
        .arg(container)
        .output()
        .unwrap_or_else(|error| panic!("failed to run `{engine} inspect {container}`: {error}"));
    assert!(
        output.status.success(),
        "`{engine} inspect {container}` failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim() == "true"
}

/// Waits until the engine reports `container` in the requested state.
///
/// Polling `inspect` is the authority here: the daemon restarts the process,
/// so a state flip proves supervision acted. Every wait is deadline-bounded and
/// fails loudly with the phase that never arrived.
async fn wait_for_container_state(
    engine: &str,
    container: &str,
    running: bool,
    timeout: Duration,
    phase: &str,
) {
    let deadline = Instant::now() + timeout;
    loop {
        if container_is_running(engine, container) == running {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "`{container}` did not reach running={running} (waiting for {phase}) within {} s",
                timeout.as_secs()
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Returns the captured log path of the app Service for `session_id`.
fn session_log_path(daemon: &TestDaemon, session_id: SessionId) -> PathBuf {
    daemon
        .data_dir()
        .join("sessions")
        .join(session_id.to_string())
        .join("logs")
        .join(format!("{APP_SERVICE}.log"))
}

/// Reads a session log, treating an absent file as empty.
fn read_session_log(path: &Path) -> String {
    match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => panic!("cannot read session log {}: {error}", path.display()),
    }
}

/// Counts the lines of `path`, failing loudly when it is missing.
fn count_lines(path: &Path) -> usize {
    let contents = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
    contents.lines().count()
}

/// Removes every cache volume labelled with `workspace`.
///
/// The daemon keeps setup-cache volumes across Sessions, so no `session.end`
/// removes them; leaving them behind would leak state between test runs.
fn remove_workspace_cache_volumes(engine: &str, workspace: &str) {
    let filter = format!("label={WORKSPACE_LABEL}={workspace}");
    let output = Command::new(engine)
        .args(["volume", "ls", "-q", "--filter"])
        .arg(&filter)
        .output()
        .unwrap_or_else(|error| panic!("failed to run `{engine} volume ls`: {error}"));
    assert!(
        output.status.success(),
        "`{engine} volume ls {filter}` failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let listing = String::from_utf8_lossy(&output.stdout);
    let names: Vec<&str> = listing
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect();

    for name in names {
        let output = Command::new(engine)
            .args(["volume", "rm"])
            .arg(name)
            .output()
            .unwrap_or_else(|error| panic!("failed to run `{engine} volume rm {name}`: {error}"));
        assert!(
            output.status.success(),
            "`{engine} volume rm {name}` failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// Turns a Service endpoint into the `host:port` [`TcpStream`] expects.
fn endpoint_authority(endpoint: &str) -> &str {
    let without_scheme = endpoint
        .split_once("://")
        .map_or(endpoint, |(_, rest)| rest);
    without_scheme.split('/').next().unwrap_or(without_scheme)
}

/// Issues one HTTP/1.1 GET and returns the response body.
async fn http_get_body(endpoint: &str) -> String {
    let authority = endpoint_authority(endpoint);
    let mut stream = TcpStream::connect(authority)
        .await
        .unwrap_or_else(|error| panic!("failed to connect to fixture app at {authority}: {error}"));
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .await
        .expect("write HTTP request");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("read HTTP response");
    let response = String::from_utf8_lossy(&response).into_owned();
    match response.split_once("\r\n\r\n") {
        Some((_, body)) => body.to_owned(),
        None => response,
    }
}

/// Waits briefly for the captured app log to contain `needle`.
///
/// Log capture may trail the readiness probe, so this polls instead of reading
/// once; a log that never appears still fails loudly with the final content.
async fn wait_for_log(path: &Path, needle: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(contents) = tokio::fs::read_to_string(path).await
            && contents.contains(needle)
        {
            return contents;
        }
        if Instant::now() >= deadline {
            return tokio::fs::read_to_string(path).await.unwrap_or_default();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Resolves the engine both the test and the daemon will use.
///
/// `TESSIK_RUNTIME` wins when set and non-empty; otherwise `docker` is
/// preferred over `podman`. The preference differs from daemon detection on
/// purpose: the daemon runs with a cleared environment, so a rootless Podman
/// that answers `info` here can still fall back to Docker inside the daemon.
/// Pinning the daemon to the engine the test resolved keeps container names,
/// labels, and `ps` results on one engine. `info` (not `--version`) proves the
/// engine can actually serve.
fn resolve_engine() -> String {
    if let Some(runtime) = std::env::var_os("TESSIK_RUNTIME")
        && !runtime.is_empty()
    {
        let runtime = runtime.to_string_lossy().into_owned();
        match Command::new(&runtime).arg("info").output() {
            Ok(output) if output.status.success() => return runtime,
            Ok(output) => panic!(
                "TESSIK_RUNTIME `{runtime}` is unusable: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
            Err(error) => panic!("TESSIK_RUNTIME `{runtime}` could not be run: {error}"),
        }
    }

    let mut failures = Vec::new();
    for candidate in ["docker", "podman"] {
        match Command::new(candidate).arg("info").output() {
            Ok(output) if output.status.success() => return candidate.to_owned(),
            Ok(output) => failures.push(format!(
                "{candidate}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )),
            Err(error) => failures.push(format!("{candidate}: {error}")),
        }
    }
    panic!(
        "no usable container runtime; set TESSIK_RUNTIME or install docker/podman ({})",
        failures.join("; ")
    );
}

/// Asserts the engine lists nothing labelled with `session_id`.
///
/// The `ps`, `network ls`, and `volume ls` listings always print a header line,
/// even when no row matches, so "empty" means the header and no data rows.
fn assert_no_labelled_resources(engine: &str, session_id: SessionId) {
    let filter = format!("label={SESSION_LABEL}={session_id}");
    let checks: [(&[&str], &str); 3] = [
        (&["ps", "-a", "--filter"], "CONTAINER ID"),
        (&["network", "ls", "--filter"], "NETWORK ID"),
        (&["volume", "ls", "--filter"], "DRIVER"),
    ];

    for (args, header) in checks {
        let output = Command::new(engine)
            .args(args)
            .arg(&filter)
            .output()
            .unwrap_or_else(|error| panic!("failed to run `{engine} {args:?}`: {error}"));
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "`{engine} {args:?} {filter}` failed: {stderr}"
        );
        let rows: Vec<&str> = stdout
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect();
        let leftovers = match rows.as_slice() {
            [] => false,
            [only] if only.contains(header) => false,
            _ => true,
        };
        assert!(
            !leftovers,
            "session {session_id} left resources behind:\n{stdout}"
        );
    }
}
