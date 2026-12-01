//! Black-box tests for the fake runtime helper.
//!
//! Every test drives the real `tessik-fake-runtime` child process through the
//! public helper API, the same seam downstream driver tests use. The helper
//! owns a temporary state root, so each test runs isolated from the others and
//! `Drop` removes every process the fake runtime started.

use std::io::{ErrorKind, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use serde_json::json;
use tessik_testkit::{FAKE_RUNTIME_BINARY, FakeRuntime, TestCommand};

/// Builds a fake-runtime invocation with the helper's child environment.
fn command(runtime: &FakeRuntime) -> TestCommand {
    let mut command = TestCommand::from_path(runtime.binary());
    for (key, value) in runtime.env() {
        command = command.env(key, value);
    }
    command
}

/// Creates the `web` container with a declared 3000/tcp port and starts it.
///
/// Returns the host port the fake runtime's port holder published.
fn start_web(runtime: &FakeRuntime) -> u16 {
    let network = command(runtime)
        .args([
            "network",
            "create",
            "--label",
            "dev.tessik.network=app",
            "app-net",
        ])
        .output()
        .expect("network create should run");
    assert!(
        network.status.success(),
        "network create failed: {}",
        String::from_utf8_lossy(&network.stderr)
    );

    let created = command(runtime)
        .args([
            "create",
            "--name",
            "web",
            "--label",
            "dev.tessik.service=web",
            "--network",
            "app-net",
            "-p",
            "127.0.0.1::3000",
            "-e",
            "RUST_LOG=info",
            "-w",
            "/app",
            "nginx:alpine",
            "nginx",
            "-g",
            "daemon off;",
        ])
        .output()
        .expect("create should run");
    assert!(
        created.status.success(),
        "create failed: {}",
        String::from_utf8_lossy(&created.stderr)
    );

    let started = command(runtime)
        .args(["start", "web"])
        .output()
        .expect("start should run");
    assert!(
        started.status.success(),
        "start failed: {}",
        String::from_utf8_lossy(&started.stderr)
    );

    runtime
        .container_port("web", 3000)
        .expect("web should publish a 3000/tcp host port")
}

#[test]
fn helper_records_invocations_and_clears_the_trace() {
    let runtime = FakeRuntime::new().expect("fake runtime helper should initialize");
    assert_eq!(
        runtime.binary().file_name().and_then(|name| name.to_str()),
        Some(FAKE_RUNTIME_BINARY)
    );

    let output = command(&runtime)
        .arg("--version")
        .output()
        .expect("version should run");
    assert!(
        output.status.success(),
        "version failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "tessik-fake-runtime version 0.1.0"
    );

    let invocations = runtime.invocations().expect("trace should parse");
    assert_eq!(invocations.len(), 1, "expected one traced invocation");
    assert_eq!(
        invocations[0].argv.last().map(String::as_str),
        Some("--version")
    );

    let env = runtime.env();
    let keys: Vec<String> = env
        .iter()
        .map(|(key, _)| key.to_string_lossy().into_owned())
        .collect();
    assert!(keys.contains(&"FAKE_RUNTIME_STATE".to_owned()));
    assert!(keys.contains(&"FAKE_RUNTIME_TRACE".to_owned()));
    assert!(keys.contains(&"FAKE_RUNTIME_SCENARIO_FILE".to_owned()));

    runtime.clear_trace().expect("clear should succeed");
    assert!(
        runtime
            .invocations()
            .expect("missing trace should read as empty")
            .is_empty()
    );
    runtime
        .clear_trace()
        .expect("clearing a missing trace should be fine");
}

#[test]
fn invocations_ignores_control_and_holder_lines() {
    let runtime = FakeRuntime::new().expect("fake runtime helper should initialize");
    command(&runtime)
        .arg("--version")
        .output()
        .expect("version should run");

    let mut trace = std::fs::OpenOptions::new()
        .append(true)
        .open(runtime.trace_path())
        .expect("trace should open for appending");
    writeln!(trace, r#"{{"argv":["control","cleanup"]}}"#).expect("control line should append");
    writeln!(trace, r#"{{"argv":["__hold","/state","web"]}}"#).expect("holder line should append");

    let invocations = runtime.invocations().expect("trace should parse");
    assert_eq!(invocations.len(), 1, "control and holder lines are ignored");
    assert_eq!(invocations[0].argv, vec!["--version".to_owned()]);
}

#[test]
fn scenario_file_changes_the_fake_runtime_behaviour() {
    let runtime = FakeRuntime::new().expect("fake runtime helper should initialize");

    runtime
        .scenario(json!({ "version_fails": true }))
        .expect("scenario should be written");
    let failed = command(&runtime)
        .arg("--version")
        .output()
        .expect("version should run");
    assert_eq!(failed.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("version probe failed"),
        "stderr should carry the scenario failure: {}",
        String::from_utf8_lossy(&failed.stderr)
    );

    runtime
        .scenario(json!({}))
        .expect("scenario should be rewritten");
    let recovered = command(&runtime)
        .arg("--version")
        .output()
        .expect("version should run");
    assert!(
        recovered.status.success(),
        "default scenario should succeed: {}",
        String::from_utf8_lossy(&recovered.stderr)
    );
}

#[test]
fn install_copies_an_executable_binary_into_bin_dir() {
    let runtime = FakeRuntime::new().expect("fake runtime helper should initialize");

    let installed = runtime.install("podman").expect("install should copy");
    assert_eq!(installed, runtime.bin_dir().join("podman"));
    assert!(installed.is_file(), "installed binary should exist");

    let mode = installed
        .metadata()
        .expect("installed binary should have metadata")
        .permissions()
        .mode();
    assert_ne!(mode & 0o111, 0, "installed binary should be executable");

    let mut command = TestCommand::from_path(&installed);
    for (key, value) in runtime.env() {
        command = command.env(key, value);
    }
    let output = command
        .arg("--version")
        .output()
        .expect("installed binary should run");
    assert!(
        output.status.success(),
        "installed version failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains(FAKE_RUNTIME_BINARY));
}

#[test]
fn control_runs_subcommands_and_returns_output_without_tracing() {
    let runtime = FakeRuntime::new().expect("fake runtime helper should initialize");

    let output = runtime
        .control(&["cleanup"])
        .expect("control cleanup should run");
    assert!(
        output.status.success(),
        "control cleanup failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let explicit = runtime
        .control(&["control", "cleanup"])
        .expect("explicit control prefix should run");
    assert!(
        explicit.status.success(),
        "explicit control cleanup failed: {}",
        String::from_utf8_lossy(&explicit.stderr)
    );

    assert!(
        runtime
            .invocations()
            .expect("trace should parse")
            .is_empty(),
        "control subcommands must not be traced"
    );
}

#[test]
fn helper_reads_the_port_holder_host_port() {
    let runtime = FakeRuntime::new().expect("fake runtime helper should initialize");
    let port = start_web(&runtime);
    assert_ne!(port, 0, "the holder should publish a nonzero host port");
}

#[test]
fn drop_kills_running_holders() {
    let runtime = FakeRuntime::new().expect("fake runtime helper should initialize");
    let port = start_web(&runtime);
    let address = SocketAddr::from(([127, 0, 0, 1], port));

    TcpStream::connect_timeout(&address, Duration::from_secs(1))
        .expect("the holder should accept connections while running");

    drop(runtime);

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match TcpStream::connect_timeout(&address, Duration::from_millis(200)) {
            // The listener is closed: the helper's cleanup stopped the holder.
            Err(error) if error.kind() == ErrorKind::ConnectionRefused => break,
            // A timed-out or still-accepted connection means something is
            // still listening; fail rather than trust a partial shutdown.
            Err(_) if Instant::now() >= deadline => {
                panic!("port {port} still accepts connections after the helper dropped")
            }
            Ok(_) if Instant::now() >= deadline => {
                panic!("port {port} still accepts connections after the helper dropped")
            }
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
