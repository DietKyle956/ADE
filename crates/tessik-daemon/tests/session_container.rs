//! Real-container test for session provisioning and teardown.
//!
//! Marked `#[ignore]` because it needs a live Podman or Docker: the ordinary
//! workspace test run skips it, and CI's Docker job runs it with
//! `cargo test --workspace --all-targets -- --ignored container_`.

use std::ffi::OsString;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use tessik_protocol::{
    Client, LOG_TAIL_LIMIT, Method, Outcome, ServiceRole, ServiceState, SessionCreateParams,
    SessionData, SessionEndParams, SessionId, SessionState,
};
use tessik_testkit::{DaemonPaths, TestDaemon, TestDaemonConfig, Workspace};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Label the daemon stamps on every container, network, and Session volume.
const SESSION_LABEL: &str = "dev.tessik.session";

/// Fixture Workspace: only the pinned `APP_IMAGE` runs the app Service.
const WORKSPACE_CONFIG: &str = r#"app_url = "http://127.0.0.1:3000"

[setup]
command = ["sh", "-c", "echo tessik-setup-ran"]
cache_dirs = ["/workspace/cache"]

[[services]]
name = "web"
role = "app"
command = ["node", "-e", "require('http').createServer((q,s)=>s.end('ok')).listen(3000,'0.0.0.0')"]
ports = [3000]
readiness = { tcp_port = 3000 }
"#;

#[tokio::test]
#[ignore = "requires container runtime"]
async fn container_session_reaches_ready_and_end_leaves_no_labelled_resources() {
    let workspace = Workspace::new().expect("create fixture Workspace");
    workspace
        .write("tessik.toml", WORKSPACE_CONFIG)
        .expect("write tessik.toml");
    let workspace_path = workspace
        .path()
        .to_str()
        .expect("Workspace path is UTF-8")
        .to_owned();

    // The testkit clears the child environment; runtime detection needs PATH.
    let daemon = TestDaemon::spawn_with(TestDaemonConfig {
        paths: DaemonPaths::Flags,
        daemon_binary: None,
        cli_binary: None,
        env: vec![(
            OsString::from("PATH"),
            std::env::var_os("PATH").unwrap_or_default(),
        )],
    })
    .await
    .expect("spawn tessikd");

    let client = Client::connect(daemon.socket_path())
        .await
        .expect("connect typed client");

    let params = serde_json::to_value(SessionCreateParams {
        workspace: workspace_path.clone(),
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

    assert_eq!(session.state, SessionState::Ready);
    assert_eq!(session.workspace.as_deref(), Some(workspace_path.as_str()));

    let web = session
        .services
        .iter()
        .find(|service| service.name == "web")
        .expect("session result carries the web Service");
    assert_eq!(web.role, ServiceRole::App);
    assert_eq!(web.state, ServiceState::Ready);
    let endpoint = web
        .endpoint
        .as_deref()
        .expect("a ready published Service reports its endpoint");
    assert!(!endpoint.is_empty(), "Service endpoint is empty");
    assert!(
        !web.log_tail.is_empty(),
        "ready Service reports an empty log tail"
    );
    assert!(
        web.log_tail.len() <= LOG_TAIL_LIMIT,
        "log tail is {} bytes, above the {LOG_TAIL_LIMIT}-byte limit",
        web.log_tail.len()
    );

    let body = http_get_body(endpoint).await;
    assert!(
        body.contains("ok"),
        "fixture app did not answer `ok` at {endpoint}: {body:?}"
    );

    let session_id = session.session_id;
    let log_path = daemon
        .data_dir()
        .join("sessions")
        .join(session_id.to_string())
        .join("logs")
        .join("web.log");
    let log = wait_for_log(&log_path, "tessik-setup-ran").await;
    assert!(
        log.contains("tessik-setup-ran"),
        "setup output missing from {}: {log:?}",
        log_path.display()
    );

    let end_params = serde_json::to_value(SessionEndParams { session_id })
        .expect("serialize session.end params");
    let ended: Outcome<SessionData> = client
        .request(Method::SessionEnd, end_params)
        .await
        .expect("session.end response");
    let ended = ended
        .into_data()
        .unwrap_or_else(|error| panic!("session.end failed: {}: {}", error.code, error.message));
    assert_eq!(ended.state, SessionState::Ended);
    assert_eq!(ended.session_id, session_id);

    let engine = resolve_engine();
    assert_no_labelled_resources(&engine, session_id);

    client.close().await;
    daemon.shutdown().await.expect("shut tessikd down");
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

/// Resolves the engine the daemon would use, failing loudly when none works.
///
/// Mirrors detection: `TESSIK_RUNTIME` wins when set and non-empty, otherwise
/// `podman` is preferred over `docker`, echoing the engine's stderr on failure.
fn resolve_engine() -> String {
    if let Some(runtime) = std::env::var_os("TESSIK_RUNTIME")
        && !runtime.is_empty()
    {
        let runtime = runtime.to_string_lossy().into_owned();
        match Command::new(&runtime).arg("--version").output() {
            Ok(output) if output.status.success() => return runtime,
            Ok(output) => panic!(
                "TESSIK_RUNTIME `{runtime}` is unusable: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
            Err(error) => panic!("TESSIK_RUNTIME `{runtime}` could not be run: {error}"),
        }
    }

    let mut failures = Vec::new();
    for candidate in ["podman", "docker"] {
        match Command::new(candidate).arg("--version").output() {
            Ok(output) if output.status.success() => return candidate.to_owned(),
            Ok(output) => failures.push(format!(
                "{candidate}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )),
            Err(error) => failures.push(format!("{candidate}: {error}")),
        }
    }
    panic!(
        "no usable container runtime; set TESSIK_RUNTIME or install podman/docker ({})",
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
