//! Black-box tests for the scripted fake container runtime.
//!
//! Every scenario runs the real `tessik-fake-runtime` child process with an
//! explicit state directory, trace file, and scenario file. Assertions read
//! only what an operator or the driver can observe: exit status, stdout,
//! stderr, the JSON state files, and the append-only JSONL trace.
//!
//! Ports are exercised by connecting a `TcpStream` to the host port the fake
//! runtime recorded, so a passing test proves a real listener was bound and a
//! stopped container really stops accepting connections.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;
use tessik_testkit::binary;

/// The fake runtime binary the testkit resolves next to the test executable.
const BINARY: &str = "tessik-fake-runtime";

/// Owns a private state directory, trace file, and scenario file for one test.
struct Harness {
    _dir: TempDir,
    state: PathBuf,
    trace: PathBuf,
    scenario: PathBuf,
}

impl Harness {
    /// Builds an isolated harness whose scenario file starts empty (defaults).
    fn new() -> Self {
        let dir = TempDir::new().expect("temp dir should be created");
        let state = dir.path().join("state");
        let trace = dir.path().join("trace.jsonl");
        let scenario = dir.path().join("scenario.json");
        fs::create_dir_all(state.as_path()).expect("state dir should be created");
        fs::write(scenario.as_path(), b"{}").expect("scenario file should be written");
        Self {
            _dir: dir,
            state,
            trace,
            scenario,
        }
    }

    /// Resolves the fake runtime binary.
    fn binary() -> PathBuf {
        binary(BINARY).expect("fake runtime binary should be built next to the test")
    }

    /// Builds a command with only this harness's runtime environment applied.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(Self::binary());
        command
            .env_remove("FAKE_RUNTIME_STATE")
            .env_remove("FAKE_RUNTIME_TRACE")
            .env_remove("FAKE_RUNTIME_SCENARIO_FILE")
            .env("FAKE_RUNTIME_STATE", &self.state)
            .env("FAKE_RUNTIME_TRACE", &self.trace)
            .env("FAKE_RUNTIME_SCENARIO_FILE", &self.scenario)
            .args(args);
        command
    }

    /// Runs the fake runtime to completion and captures its output.
    fn run(&self, args: &[&str]) -> Output {
        self.command(args)
            .output()
            .expect("fake runtime should be spawnable")
    }

    /// Runs `control cleanup`, ignoring a missing binary or nonzero status.
    fn cleanup(&self) {
        let _ = self.command(&["control", "cleanup"]).output();
    }

    /// Writes a scenario file for the next invocations.
    fn scenario(&self, scenario: Value) {
        let bytes = serde_json::to_vec(&scenario).expect("scenario should serialize");
        fs::write(self.scenario.as_path(), bytes).expect("scenario file should be written");
    }

    /// Reads the trace file as parsed JSONL entries, empty when absent.
    fn invocations(&self) -> Vec<Value> {
        let Ok(text) = fs::read_to_string(self.trace.as_path()) else {
            return Vec::new();
        };
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).expect("trace line should be JSON"))
            .collect()
    }

    /// Returns the path of `containers/<name>.json`.
    fn container_file(&self, name: &str) -> PathBuf {
        self.state.join("containers").join(format!("{name}.json"))
    }

    /// Reads `containers/<name>.json`.
    fn container(&self, name: &str) -> Value {
        let path = self.state.join("containers").join(format!("{name}.json"));
        let text = fs::read_to_string(path).expect("container record should exist");
        serde_json::from_str(&text).expect("container record should be JSON")
    }

    /// Reads `networks.json`, empty object when absent.
    fn networks(&self) -> Value {
        read_json_or(&self.state.join("networks.json"), json!({}))
    }

    /// Reads `volumes.json`, empty object when absent.
    fn volumes(&self) -> Value {
        read_json_or(&self.state.join("volumes.json"), json!({}))
    }

    /// Returns the harness temp root.
    fn root(&self) -> &Path {
        self._dir.path()
    }

    /// Returns the state directory as a string for hidden-mode invocations.
    fn state_string(&self) -> String {
        self.state.to_string_lossy().into_owned()
    }

    /// Returns the host port the fake runtime recorded for a container port.
    fn host_port(&self, name: &str, container_port: u16) -> u16 {
        let ports = self.container(name)["ports"]
            .as_array()
            .expect("container ports should be an array")
            .clone();
        ports
            .iter()
            .find(|entry| entry["container"].as_u64() == Some(u64::from(container_port)))
            .and_then(|entry| entry["host"].as_u64())
            .and_then(|port| u16::try_from(port).ok())
            .unwrap_or_else(|| panic!("container {name} should have a bound port {container_port}"))
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// Reads JSON from `path`, falling back to `fallback` when the file is absent.
fn read_json_or(path: &Path, fallback: Value) -> Value {
    match fs::read_to_string(path) {
        Ok(text) if !text.trim().is_empty() => {
            serde_json::from_str(&text).expect("state file should be JSON")
        }
        _ => fallback,
    }
}

/// Asserts an output succeeded and returns its stdout.
fn success(output: &Output) -> String {
    assert!(
        output.status.success(),
        "expected success, got {:?}; stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Asserts an output failed with `code` and contains `stderr` on stderr.
fn failure(output: &Output, code: i32, stderr: &str) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "unexpected exit; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let actual = String::from_utf8_lossy(&output.stderr);
    assert!(
        actual.contains(stderr),
        "stderr {actual:?} should contain {stderr:?}"
    );
}

/// Retries `connect` until it succeeds or the deadline expires.
fn wait_for_port(port: u16) -> TcpStream {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Ok(stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(100)) {
            return stream;
        }
        assert!(
            Instant::now() < deadline,
            "nothing accepted connections on 127.0.0.1:{port}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Retries `TcpStream::connect` until it is refused or the deadline expires.
fn wait_for_closed(port: u16) {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match TcpStream::connect_timeout(&addr, Duration::from_millis(100)) {
            Ok(_) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(_) => panic!("127.0.0.1:{port} still accepted a connection"),
            Err(_) => return,
        }
    }
}

/// Sends one HTTP request to the holder on `port` and returns its raw reply.
///
/// The holder closes the connection after answering, so reading to EOF yields
/// the complete response, status line and body included.
fn http_get(port: u16) -> String {
    let mut stream = wait_for_port(port);
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("read timeout should be accepted");
    stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .expect("request should be written");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .expect("response should be readable");
    response
}

#[test]
fn version_probe_prints_name_and_version() {
    let harness = Harness::new();

    let output = harness.run(&["--version"]);

    assert_eq!(success(&output), "tessik-fake-runtime version 0.1.0\n");
}

#[test]
fn trace_records_one_line_per_public_invocation() {
    let harness = Harness::new();

    success(&harness.run(&["--version"]));
    success(&harness.run(&["--version"]));

    let invocations = harness.invocations();
    assert_eq!(
        invocations,
        vec![
            json!({"argv": ["--version"]}),
            json!({"argv": ["--version"]})
        ]
    );
}

#[test]
fn trace_excludes_control_and_holder_invocations() {
    let harness = Harness::new();

    success(&harness.run(&["--version"]));
    success(&harness.run(&["control", "cleanup"]));
    // The hidden holder exits nonzero for an unknown container; the point is
    // that it never writes a trace line either way.
    let _ = harness.run(&["__hold", &harness.state_string(), "missing"]);

    assert_eq!(harness.invocations(), vec![json!({"argv": ["--version"]})]);
}

#[test]
fn info_defaults_to_rootless_and_honours_an_explicit_rootful_scenario() {
    let harness = Harness::new();

    let defaulted = harness.run(&["info", "--format", "{{.Host.Security.Rootless}}"]);
    assert_eq!(success(&defaulted), "true\n");

    harness.scenario(json!({"rootless": true}));
    let rootless = harness.run(&["info", "--format", "{{.Host.Security.Rootless}}"]);
    assert_eq!(success(&rootless), "true\n");

    harness.scenario(json!({"rootless": false}));
    let rootful = harness.run(&["info", "--format", "{{.Host.Security.Rootless}}"]);
    assert_eq!(success(&rootful), "false\n");
}

#[test]
fn version_fails_scenario_reports_a_probe_failure() {
    let harness = Harness::new();
    harness.scenario(json!({"version_fails": true}));

    let output = harness.run(&["--version"]);

    failure(&output, 1, "Error: version probe failed");
    assert!(
        output.stdout.is_empty(),
        "failed probe should print nothing on stdout"
    );
    assert_eq!(
        harness.invocations(),
        vec![json!({"argv": ["--version"]})],
        "a failing public invocation is still traced"
    );
}

#[test]
fn version_and_info_work_without_a_state_directory() {
    let harness = Harness::new();

    let version = harness
        .command(&["--version"])
        .env_remove("FAKE_RUNTIME_STATE")
        .output()
        .expect("fake runtime should spawn");
    assert_eq!(success(&version), "tessik-fake-runtime version 0.1.0\n");

    let info = harness
        .command(&["info", "--format", "{{.Host.Security.Rootless}}"])
        .env_remove("FAKE_RUNTIME_STATE")
        .output()
        .expect("fake runtime should spawn");
    assert_eq!(success(&info), "true\n");
}

#[test]
fn pull_pulls_silently_unless_the_scenario_fails_it() {
    let harness = Harness::new();

    let pulled = harness.run(&["pull", "alpine:3"]);
    assert_eq!(success(&pulled), "");
    assert!(pulled.stderr.is_empty());

    harness.scenario(json!({"pull_fails": {"exit_code": 125, "stderr": "pull access denied"}}));
    let denied = harness.run(&["pull", "private:latest"]);
    assert_eq!(denied.status.code(), Some(125));
    assert!(denied.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&denied.stderr),
        "pull access denied"
    );

    assert_eq!(
        harness.invocations(),
        vec![
            json!({"argv": ["pull", "alpine:3"]}),
            json!({"argv": ["pull", "private:latest"]})
        ]
    );
}

#[test]
fn delayed_invocation_writes_the_trace_before_sleeping() {
    let harness = Harness::new();
    harness.scenario(json!({"delay_ms": 2500}));

    let started = Instant::now();
    let mut child = harness
        .command(&["info", "--format", "{{.Host.Security.Rootless}}"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("fake runtime should spawn");

    let deadline = started + Duration::from_secs(1);
    while harness.invocations().is_empty() {
        assert!(
            Instant::now() < deadline,
            "trace line should be written before the scenario delay"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        child
            .try_wait()
            .expect("child should be pollable")
            .is_none(),
        "invocation should still be inside its scenario delay"
    );

    child.wait().expect("delayed invocation should finish");
    assert!(
        started.elapsed() >= Duration::from_millis(2000),
        "the scenario delay should have elapsed before the invocation finished"
    );
}

#[test]
fn network_create_records_labels_and_trace_keeps_argv_verbatim() {
    let harness = Harness::new();

    let output = harness.run(&[
        "network",
        "create",
        "--label",
        "dev.tessik.project=ade",
        "--label",
        "note=a b;c",
        "ade-net",
    ]);
    success(&output);

    assert_eq!(
        harness.networks(),
        json!({"ade-net": {"labels": {
            "dev.tessik.project": "ade",
            "note": "a b;c"
        }}})
    );
    assert_eq!(
        harness.invocations(),
        vec![json!({"argv": [
            "network",
            "create",
            "--label",
            "dev.tessik.project=ade",
            "--label",
            "note=a b;c",
            "ade-net"
        ]})]
    );
}

#[test]
fn network_create_rejects_duplicates() {
    let harness = Harness::new();
    success(&harness.run(&["network", "create", "ade-net"]));

    let duplicate = harness.run(&["network", "create", "ade-net"]);

    failure(&duplicate, 125, "Error: network ade-net already exists");
}

#[test]
fn network_rm_removes_and_reports_missing_networks() {
    let harness = Harness::new();
    success(&harness.run(&["network", "create", "ade-net"]));

    success(&harness.run(&["network", "rm", "ade-net"]));
    assert_eq!(harness.networks(), json!({}));

    let missing = harness.run(&["network", "rm", "ade-net"]);
    failure(&missing, 125, "Error: no such network: ade-net");
}

#[test]
fn volume_create_rm_and_missing_follow_the_network_pattern() {
    let harness = Harness::new();

    success(&harness.run(&["volume", "create", "--label", "k=v", "ade-vol"]));
    assert_eq!(
        harness.volumes(),
        json!({"ade-vol": {"labels": {"k": "v"}}})
    );

    let duplicate = harness.run(&["volume", "create", "--label", "k=w", "ade-vol"]);
    assert_eq!(
        success(&duplicate).trim(),
        "ade-vol",
        "a duplicate create should print the existing name"
    );
    assert_eq!(
        harness.volumes(),
        json!({"ade-vol": {"labels": {"k": "v"}}}),
        "a duplicate create should keep the original record"
    );

    success(&harness.run(&["volume", "rm", "ade-vol"]));
    assert_eq!(harness.volumes(), json!({}));

    let missing = harness.run(&["volume", "rm", "ade-vol"]);
    failure(&missing, 125, "Error: no such volume: ade-vol");
}

#[test]
fn volume_create_conflict_scenario_matches_podman() {
    let harness = Harness::new();

    success(&harness.run(&["volume", "create", "--label", "k=v", "ade-vol"]));
    harness.scenario(json!({ "volume_create_conflicts": true }));

    let conflict = harness.run(&["volume", "create", "--label", "k=w", "ade-vol"]);
    failure(
        &conflict,
        125,
        "Error: volume with name ade-vol already exists: volume already exists",
    );
    assert_eq!(
        harness.volumes(),
        json!({"ade-vol": {"labels": {"k": "v"}}}),
        "a conflicting create should keep the original record"
    );
}

#[test]
fn volume_inspect_prints_stored_labels_and_reports_missing_volumes() {
    let harness = Harness::new();
    success(&harness.run(&[
        "volume",
        "create",
        "--label",
        "dev.tessik.project=ade",
        "--label",
        "note=a b;c",
        "ade-vol",
    ]));

    let inspected: Value =
        serde_json::from_str(&success(&harness.run(&["volume", "inspect", "ade-vol"])))
            .expect("volume inspect should be JSON");
    assert_eq!(
        inspected,
        json!([{
            "Name": "ade-vol",
            "Driver": "local",
            "Labels": {"dev.tessik.project": "ade", "note": "a b;c"}
        }])
    );

    let missing = harness.run(&["volume", "inspect", "ghost-vol"]);
    failure(&missing, 125, "Error: no such volume: ghost-vol");
}

#[test]
fn create_records_every_declared_container_field() {
    let harness = Harness::new();

    let output = harness.run(&[
        "create",
        "--name",
        "web",
        "--label",
        "dev.tessik.service=web",
        "--network",
        "ade-net",
        "-p",
        "127.0.0.1::3000",
        "-v",
        "/tmp/app:/app",
        "-v",
        "ade-vol:/data",
        "-e",
        "NODE_ENV=development",
        "-w",
        "/app",
        "node:20",
        "npm",
        "run",
        "dev",
    ]);

    assert_eq!(success(&output), "web\n");
    assert_eq!(
        harness.container("web"),
        json!({
            "name": "web",
            "image": "node:20",
            "command": ["npm", "run", "dev"],
            "env": {"NODE_ENV": "development"},
            "labels": {"dev.tessik.service": "web"},
            "network": "ade-net",
            "mounts": [
                {"kind": "bind", "source": "/tmp/app", "target": "/app"},
                {"kind": "volume", "source": "ade-vol", "target": "/data"}
            ],
            "ports": [{"container": 3000, "host": null}],
            "status": "created",
            "exit_code": null,
            "logs": [],
            "holder_pid": null
        })
    );
}

#[test]
fn inspect_created_container_reports_docker_shape() {
    let harness = Harness::new();
    success(&harness.run(&["create", "--name", "web", "node:20", "sleep", "infinity"]));

    let output = harness.run(&["inspect", "web"]);

    let document: Value = serde_json::from_str(&success(&output)).expect("inspect should be JSON");
    assert_eq!(
        document,
        json!([{
            "Name": "web",
            "State": {"Status": "created", "ExitCode": null, "Error": ""},
            "NetworkSettings": {"Ports": {}}
        }])
    );
}

#[test]
fn inspect_reports_missing_containers() {
    let harness = Harness::new();

    let output = harness.run(&["inspect", "ghost"]);

    failure(&output, 125, "Error: no such container: ghost");
}

#[test]
fn start_binds_declared_ports_and_stop_closes_them() {
    let harness = Harness::new();
    success(&harness.run(&[
        "create",
        "--name",
        "web",
        "-p",
        "127.0.0.1::3000",
        "node:20",
        "sleep",
        "infinity",
    ]));

    success(&harness.run(&["start", "web"]));

    let running = harness.container("web");
    assert_eq!(running["status"], json!("running"));
    assert_eq!(running["exit_code"], json!(null));
    assert!(
        running["holder_pid"].as_u64().is_some(),
        "a started container should record its holder"
    );
    let port = harness.host_port("web", 3000);
    let _open = wait_for_port(port);

    let inspect: Value = serde_json::from_str(&success(&harness.run(&["inspect", "web"])))
        .expect("inspect should be JSON");
    assert_eq!(
        inspect[0]["NetworkSettings"]["Ports"],
        json!({"3000/tcp": [{"HostIp": "127.0.0.1", "HostPort": port.to_string()}]})
    );

    success(&harness.run(&["stop", "-t", "5", "web"]));
    wait_for_closed(port);

    let stopped = harness.container("web");
    assert_eq!(stopped["status"], json!("exited"));
    assert_eq!(stopped["exit_code"], json!(0));
    assert_eq!(stopped["holder_pid"], json!(null));
    let inspect: Value = serde_json::from_str(&success(&harness.run(&["inspect", "web"])))
        .expect("inspect should be JSON");
    assert_eq!(inspect[0]["NetworkSettings"]["Ports"], json!({}));
}

#[test]
fn held_ports_answer_http_and_the_scenario_can_fail_them() {
    let harness = Harness::new();
    success(&harness.run(&[
        "create",
        "--name",
        "web",
        "-p",
        "127.0.0.1::3000",
        "node:20",
    ]));
    success(&harness.run(&["start", "web"]));
    let port = harness.host_port("web", 3000);
    let traced = harness.invocations();

    let healthy = http_get(port);
    assert!(
        healthy.starts_with("HTTP/1.1 200 "),
        "unexpected status line: {healthy:?}"
    );
    assert!(
        healthy.ends_with("\r\n\r\nok"),
        "unexpected body: {healthy:?}"
    );

    harness.scenario(json!({"http_status": {"web": 503}}));
    let failing = http_get(port);
    assert!(
        failing.starts_with("HTTP/1.1 503 "),
        "the scenario status should replace the default: {failing:?}"
    );
    assert!(
        failing.ends_with("\r\n\r\nunhealthy"),
        "unexpected failure body: {failing:?}"
    );

    assert_eq!(
        harness.invocations(),
        traced,
        "serving HTTP must not add trace entries"
    );
}

#[test]
fn start_without_declared_ports_runs_without_binding() {
    let harness = Harness::new();
    success(&harness.run(&["create", "--name", "batch", "alpine:3", "true"]));

    success(&harness.run(&["start", "batch"]));

    let running = harness.container("batch");
    assert_eq!(running["status"], json!("running"));
    assert_eq!(running["holder_pid"], json!(null));
    let inspect: Value = serde_json::from_str(&success(&harness.run(&["inspect", "batch"])))
        .expect("inspect should be JSON");
    assert_eq!(inspect[0]["NetworkSettings"]["Ports"], json!({}));
}

#[test]
fn never_ready_scenario_starts_without_binding_ports() {
    let harness = Harness::new();
    harness.scenario(json!({"never_ready": ["web"]}));
    success(&harness.run(&[
        "create",
        "--name",
        "web",
        "-p",
        "127.0.0.1::3000",
        "node:20",
        "sleep",
        "infinity",
    ]));
    success(&harness.run(&[
        "create",
        "--name",
        "api",
        "--label",
        "dev.tessik.service=web",
        "-p",
        "127.0.0.1::3000",
        "node:20",
        "sleep",
        "infinity",
    ]));

    success(&harness.run(&["start", "web"]));
    success(&harness.run(&["start", "api"]));

    for name in ["web", "api"] {
        let running = harness.container(name);
        assert_eq!(running["status"], json!("running"));
        assert_eq!(running["ports"][0]["host"], json!(null));
        let inspect: Value = serde_json::from_str(&success(&harness.run(&["inspect", name])))
            .expect("inspect should be JSON");
        assert_eq!(inspect[0]["NetworkSettings"]["Ports"], json!({}));
    }
}

#[test]
fn crash_on_start_scenario_exits_with_code_one_and_logs_the_crash() {
    let harness = Harness::new();
    harness.scenario(json!({"crash_on_start": ["db"]}));
    success(&harness.run(&[
        "create",
        "--name",
        "db",
        "-p",
        "127.0.0.1::5432",
        "postgres:16",
    ]));

    success(&harness.run(&["start", "db"]));

    let crashed = harness.container("db");
    assert_eq!(crashed["status"], json!("exited"));
    assert_eq!(crashed["exit_code"], json!(1));
    assert_eq!(
        crashed["logs"],
        json!(["fake runtime: simulated crash"]),
        "crash should be visible in the container log"
    );
    let inspect: Value = serde_json::from_str(&success(&harness.run(&["inspect", "db"])))
        .expect("inspect should be JSON");
    assert_eq!(inspect[0]["State"]["Status"], json!("exited"));
    assert_eq!(inspect[0]["State"]["ExitCode"], json!(1));
    assert_eq!(inspect[0]["NetworkSettings"]["Ports"], json!({}));
}

#[test]
fn rm_force_removes_the_container_and_stops_its_holder() {
    let harness = Harness::new();
    success(&harness.run(&[
        "create",
        "--name",
        "web",
        "-p",
        "127.0.0.1::3000",
        "node:20",
    ]));
    success(&harness.run(&["start", "web"]));
    let port = harness.host_port("web", 3000);
    let _open = wait_for_port(port);

    success(&harness.run(&["rm", "-f", "web"]));
    wait_for_closed(port);

    assert!(
        !harness.container_file("web").exists(),
        "container record should be deleted"
    );
    failure(
        &harness.run(&["rm", "-f", "web"]),
        125,
        "Error: no such container: web",
    );
}

#[test]
fn stop_and_start_report_missing_containers() {
    let harness = Harness::new();

    failure(
        &harness.run(&["stop", "-t", "1", "ghost"]),
        125,
        "Error: no such container: ghost",
    );
    failure(
        &harness.run(&["start", "ghost"]),
        125,
        "Error: no such container: ghost",
    );
}

#[test]
fn exec_on_a_running_container_succeeds_with_empty_output() {
    let harness = Harness::new();
    success(&harness.run(&["create", "--name", "web", "node:20", "sleep", "infinity"]));
    success(&harness.run(&["start", "web"]));

    let output = harness.run(&[
        "exec",
        "-w",
        "/app",
        "-e",
        "NODE_ENV=development",
        "web",
        "ls",
    ]);

    assert_eq!(success(&output), "");
    assert!(output.stderr.is_empty());
}

#[test]
fn exec_on_a_created_container_reports_it_is_not_running() {
    let harness = Harness::new();
    success(&harness.run(&["create", "--name", "web", "node:20"]));

    let output = harness.run(&["exec", "web", "ls"]);

    failure(&output, 125, "Error: container web is not running");
}

#[test]
fn exec_failures_use_the_first_matching_prefix() {
    let harness = Harness::new();
    harness.scenario(json!({"exec_failures": [
        {"match": ["npm", "ci"], "exit_code": 1, "stdout": "ci stdout", "stderr": "install failed"},
        {"match": ["npm"], "exit_code": 7, "stdout": "", "stderr": "npm generic"},
        {"match": ["sh"], "exit_code": 2, "stdout": "no trailing newline", "stderr": ""}
    ]}));
    success(&harness.run(&["create", "--name", "web", "node:20"]));
    success(&harness.run(&["start", "web"]));

    let ci = harness.run(&["exec", "web", "npm", "ci"]);
    assert_eq!(ci.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&ci.stdout), "ci stdout");
    assert_eq!(String::from_utf8_lossy(&ci.stderr), "install failed");

    let npm = harness.run(&["exec", "web", "npm", "run", "build"]);
    assert_eq!(npm.status.code(), Some(7));
    assert_eq!(String::from_utf8_lossy(&npm.stderr), "npm generic");

    let sh = harness.run(&["exec", "web", "sh", "-c", "echo hi"]);
    assert_eq!(sh.status.code(), Some(2));
    assert_eq!(String::from_utf8_lossy(&sh.stdout), "no trailing newline");

    let unmatched = harness.run(&["exec", "web", "ls"]);
    assert_eq!(success(&unmatched), "");
}

#[test]
fn logs_print_preloaded_scenario_lines_by_name_or_service_label() {
    let harness = Harness::new();
    harness.scenario(json!({"log_lines": {"web": ["listening on 3000", "ready"]}}));
    success(&harness.run(&["create", "--name", "web", "node:20"]));
    success(&harness.run(&[
        "create",
        "--name",
        "api",
        "--label",
        "dev.tessik.service=web",
        "node:20",
    ]));
    success(&harness.run(&["create", "--name", "quiet", "alpine:3"]));

    assert_eq!(
        success(&harness.run(&["logs", "web"])),
        "listening on 3000\nready\n"
    );
    assert_eq!(
        success(&harness.run(&["logs", "api"])),
        "listening on 3000\nready\n"
    );
    assert_eq!(success(&harness.run(&["logs", "quiet"])), "");

    failure(
        &harness.run(&["logs", "ghost"]),
        125,
        "Error: no such container: ghost",
    );
}

#[test]
fn control_crash_marks_the_container_exited_and_stops_its_holder() {
    let harness = Harness::new();
    success(&harness.run(&[
        "create",
        "--name",
        "web",
        "-p",
        "127.0.0.1::3000",
        "node:20",
    ]));
    success(&harness.run(&["start", "web"]));
    let port = harness.host_port("web", 3000);
    let _open = wait_for_port(port);

    success(&harness.run(&["control", "crash", "web"]));
    wait_for_closed(port);

    let crashed = harness.container("web");
    assert_eq!(crashed["status"], json!("exited"));
    assert_eq!(crashed["exit_code"], json!(1));
    assert_eq!(crashed["holder_pid"], json!(null));
    assert_eq!(
        crashed["logs"],
        json!(["fake runtime: simulated crash"]),
        "control crash should append the simulated crash line"
    );
    let traced: Vec<Value> = harness
        .invocations()
        .into_iter()
        .map(|entry| entry["argv"][0].clone())
        .collect();
    assert_eq!(traced, vec![json!("create"), json!("start")]);
}

#[test]
fn control_log_appends_joined_text_without_tracing() {
    let harness = Harness::new();
    success(&harness.run(&["create", "--name", "web", "node:20"]));

    success(&harness.run(&["control", "log", "web", "hello", "world"]));

    assert_eq!(success(&harness.run(&["logs", "web"])), "hello world\n");
    assert_eq!(
        harness.invocations(),
        vec![
            json!({"argv": ["create", "--name", "web", "node:20"]}),
            json!({"argv": ["logs", "web"]})
        ]
    );
}

#[test]
fn control_cleanup_stops_every_holder_and_never_fails_on_empty_state() {
    let harness = Harness::new();
    success(&harness.run(&[
        "create",
        "--name",
        "web",
        "-p",
        "127.0.0.1::3000",
        "node:20",
    ]));
    success(&harness.run(&["create", "--name", "batch", "alpine:3"]));
    success(&harness.run(&["start", "web"]));
    success(&harness.run(&["start", "batch"]));
    let port = harness.host_port("web", 3000);
    let _open = wait_for_port(port);

    success(&harness.run(&["control", "cleanup"]));
    wait_for_closed(port);

    for name in ["web", "batch"] {
        let container = harness.container(name);
        assert_eq!(container["status"], json!("exited"));
        assert_eq!(container["holder_pid"], json!(null));
    }
    assert!(
        !harness
            .state
            .join("containers")
            .join("web.ports.json")
            .exists(),
        "cleanup should remove the bound-port document"
    );
    success(&harness.run(&["control", "cleanup"]));

    let empty = Harness::new();
    success(&empty.run(&["control", "cleanup"]));
}

#[test]
fn start_binds_every_declared_container_port() {
    let harness = Harness::new();
    success(&harness.run(&[
        "create",
        "--name",
        "web",
        "-p",
        "127.0.0.1::3000",
        "-p",
        "127.0.0.1::9229",
        "node:20",
    ]));

    success(&harness.run(&["start", "web"]));

    let http = harness.host_port("web", 3000);
    let inspector = harness.host_port("web", 9229);
    let _http = wait_for_port(http);
    let _inspector = wait_for_port(inspector);
    let inspect: Value = serde_json::from_str(&success(&harness.run(&["inspect", "web"])))
        .expect("inspect should be JSON");
    let ports = &inspect[0]["NetworkSettings"]["Ports"];
    assert_eq!(ports["3000/tcp"][0]["HostPort"], json!(http.to_string()));
    assert_eq!(
        ports["9229/tcp"][0]["HostPort"],
        json!(inspector.to_string())
    );

    success(&harness.run(&["stop", "web"]));
    wait_for_closed(http);
    wait_for_closed(inspector);
}

#[test]
fn crash_on_start_matches_the_service_label_too() {
    let harness = Harness::new();
    harness.scenario(json!({"crash_on_start": ["db"]}));
    success(&harness.run(&[
        "create",
        "--name",
        "primary",
        "--label",
        "dev.tessik.service=db",
        "postgres:16",
    ]));

    success(&harness.run(&["start", "primary"]));

    let crashed = harness.container("primary");
    assert_eq!(crashed["status"], json!("exited"));
    assert_eq!(crashed["exit_code"], json!(1));
    assert_eq!(crashed["logs"], json!(["fake runtime: simulated crash"]));
}

#[test]
fn start_failures_scenario_fails_the_start_without_running_the_container() {
    let harness = Harness::new();
    harness.scenario(json!({"start_failures": ["web"]}));
    success(&harness.run(&[
        "create",
        "--name",
        "web",
        "-p",
        "127.0.0.1::3000",
        "node:20",
    ]));

    failure(
        &harness.run(&["start", "web"]),
        125,
        "Error: failed to start container web: start failed",
    );

    let untouched = harness.container("web");
    assert_eq!(
        untouched["status"],
        json!("created"),
        "a failed start must leave the container unstarted"
    );
    assert_eq!(untouched["exit_code"], json!(null));
    assert_eq!(untouched["holder_pid"], json!(null));
    assert_eq!(untouched["ports"][0]["host"], json!(null));
    let inspect: Value = serde_json::from_str(&success(&harness.run(&["inspect", "web"])))
        .expect("inspect should be JSON");
    assert_eq!(inspect[0]["State"]["Status"], json!("created"));
    assert_eq!(inspect[0]["NetworkSettings"]["Ports"], json!({}));
}

#[test]
fn stopping_a_never_started_container_records_a_clean_exit() {
    let harness = Harness::new();
    success(&harness.run(&["create", "--name", "web", "node:20"]));

    success(&harness.run(&["stop", "-t", "1", "web"]));

    let stopped = harness.container("web");
    assert_eq!(stopped["status"], json!("exited"));
    assert_eq!(stopped["exit_code"], json!(0));
    assert_eq!(stopped["holder_pid"], json!(null));
    assert_eq!(stopped["ports"], json!([]));
}

#[test]
fn volume_short_form_parses_bind_sources_verbatim_and_named_volumes() {
    let harness = Harness::new();
    let source = harness.root().join("data, with space");
    fs::create_dir_all(&source).expect("bind source should be created");
    let bind_source = source.to_string_lossy().into_owned();
    let bind_mount = format!("{bind_source}:/app");

    success(&harness.run(&[
        "create",
        "--name",
        "web",
        "-v",
        bind_mount.as_str(),
        "-v",
        "ade-vol:/data",
        "node:20",
    ]));

    assert_eq!(
        harness.container("web")["mounts"],
        json!([
            {"kind": "bind", "source": bind_source, "target": "/app"},
            {"kind": "volume", "source": "ade-vol", "target": "/data"}
        ])
    );
}

#[test]
fn invalid_volume_specification_is_rejected() {
    let harness = Harness::new();

    let no_target = harness.run(&["create", "--name", "web", "-v", "/src", "node:20"]);
    failure(&no_target, 125, "Error: invalid volume specification: /src");

    let relative_target =
        harness.run(&["create", "--name", "web", "-v", "ade-vol:data", "node:20"]);
    failure(
        &relative_target,
        125,
        "Error: invalid volume specification: ade-vol:data",
    );

    assert!(
        !harness.container_file("web").exists(),
        "a rejected volume spec must not create a container record"
    );
}

#[test]
fn logs_replay_stored_stdout_lines_and_scenario_stderr_lines() {
    let harness = Harness::new();
    harness.scenario(json!({
        "log_lines": {"web": ["listening on 3000"]},
        "log_stderr_lines": {"web": ["deprecated option", "retrying"]}
    }));
    success(&harness.run(&["create", "--name", "web", "node:20"]));
    success(&harness.run(&[
        "create",
        "--name",
        "api",
        "--label",
        "dev.tessik.service=web",
        "node:20",
    ]));

    for name in ["web", "api"] {
        let output = harness.run(&["logs", name]);
        assert_eq!(success(&output), "listening on 3000\n");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            "deprecated option\nretrying\n"
        );
    }
}

#[test]
fn failing_setup_scenario_returns_the_configured_failure() {
    let harness = Harness::new();
    harness.scenario(json!({"exec_failures": [
        {"match": ["npm", "ci"], "exit_code": 1, "stdout": "", "stderr": "install failed"}
    ]}));
    success(&harness.run(&["create", "--name", "web", "node:20"]));
    success(&harness.run(&["start", "web"]));

    let setup = harness.run(&["exec", "web", "npm", "ci"]);

    assert_eq!(setup.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&setup.stderr), "install failed");
}
