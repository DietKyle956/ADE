//! Scripted, Podman/Docker-compatible container runtime for tests.
//!
//! This binary never talks to a real container engine. It records every public
//! invocation in an append-only JSONL trace and emulates just enough state
//! (networks, volumes, containers, logs, ports) for the container runtime
//! driver to be exercised as a black box.
//!
//! Environment:
//! - `FAKE_RUNTIME_STATE`: directory holding the emulated runtime state.
//! - `FAKE_RUNTIME_TRACE`: path of the JSONL trace file.
//! - `FAKE_RUNTIME_SCENARIO_FILE`: optional JSON scenario file.
//!
//! `control` and the hidden `__hold` holder subcommand are never traced.

use std::env;
use std::fs;
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio, exit};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

/// Exit code a container engine uses for command-level failures.
const FAILURE_EXIT: i32 = 125;

/// The public runtime version reported by `--version`.
const VERSION_LINE: &str = "tessik-fake-runtime version 0.1.0";

fn main() {
    let argv: Vec<String> = env::args().skip(1).collect();
    let Some(command) = argv.first().map(String::as_str) else {
        eprintln!("Error: missing command");
        exit(FAILURE_EXIT);
    };

    match command {
        // Hidden helper that holds declared container ports open.
        "__hold" => exit(hold(&argv[1..])),
        // Test control channel: never traced, never part of the driver surface.
        "control" => exit(control(&argv[1..])),
        _ => {
            trace(&argv);
            let scenario = Scenario::load();
            let delay = scenario.delay_ms();
            if delay > 0 {
                thread::sleep(Duration::from_millis(delay));
            }
            exit(run(command, &argv[1..], &scenario));
        }
    }
}

/// Appends one JSONL trace line describing a public invocation.
///
/// The program name is not part of `argv`; the line records the arguments
/// exactly as the driver passed them. Tracing is best effort: an unset or
/// unwritable trace path must not change runtime behaviour.
fn trace(argv: &[String]) {
    let Ok(path) = env::var("FAKE_RUNTIME_TRACE") else {
        return;
    };
    let line = json!({ "argv": argv }).to_string();
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(format!("{line}\n").as_bytes());
    }
}

/// Dispatches a public runtime invocation.
fn run(command: &str, args: &[String], scenario: &Scenario) -> i32 {
    match command {
        "--version" => {
            if scenario.flag("version_fails") {
                eprintln!("Error: version probe failed");
                return 1;
            }
            println!("{VERSION_LINE}");
            0
        }
        "info" => {
            println!("{}", scenario.rootless());
            0
        }
        "network" => with_state(|state| network_command(state, args)),
        "volume" => with_state(|state| volume_command(state, args, scenario)),
        "create" => with_state(|state| create_container(state, args, scenario)),
        "inspect" => with_state(|state| inspect_container(state, args)),
        "start" => with_state(|state| start_container(state, args, scenario)),
        "stop" => with_state(|state| stop_container(state, args)),
        "rm" => with_state(|state| remove_container(state, args)),
        "exec" => with_state(|state| exec_container(state, args, scenario)),
        "logs" => with_state(|state| logs_container(state, args, scenario)),
        "pull" => match scenario.pull_failure() {
            Some((code, stdout, stderr)) => emit(code, &stdout, &stderr),
            None => 0,
        },
        _ => {
            eprintln!("Error: unknown command: {command}");
            FAILURE_EXIT
        }
    }
}

/// The optional scenario document steering this fake runtime.
///
/// A missing, empty, or malformed file falls back to the defaults: rootful,
/// no failures, no delay, no preloaded logs, and a `200` HTTP answer for every
/// held port (`http_status` maps a container name or service label to a code).
struct Scenario {
    value: Value,
}

impl Scenario {
    /// Loads the scenario named by `FAKE_RUNTIME_SCENARIO_FILE`.
    fn load() -> Self {
        let value = env::var_os("FAKE_RUNTIME_SCENARIO_FILE")
            .and_then(|path| fs::read_to_string(path).ok())
            .filter(|text| !text.trim().is_empty())
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_else(|| json!({}));
        Self { value }
    }

    /// Reads a boolean flag, defaulting to `false`.
    fn flag(&self, key: &str) -> bool {
        self.value
            .get(key)
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    /// Reads a non-negative integer, defaulting to `0`.
    fn number(&self, key: &str) -> u64 {
        self.value.get(key).and_then(Value::as_u64).unwrap_or(0)
    }

    /// Reports whether the emulated engine runs rootless.
    ///
    /// Podman is rootless by default, so an omitted key means rootless; only
    /// an explicit `"rootless": false` selects a rootful engine.
    fn rootless(&self) -> bool {
        self.value
            .get("rootless")
            .and_then(Value::as_bool)
            .unwrap_or(true)
    }

    /// Reads the configured scenario delay.
    fn delay_ms(&self) -> u64 {
        self.number("delay_ms")
    }

    /// Returns the configured `pull_fails` outcome, when present.
    fn pull_failure(&self) -> Option<(i32, String, String)> {
        let entry = self.value.get("pull_fails")?;
        let code = entry["exit_code"]
            .as_i64()
            .and_then(|code| i32::try_from(code).ok())
            .unwrap_or(FAILURE_EXIT);
        let stdout = entry["stdout"].as_str().unwrap_or("");
        let stderr = entry["stderr"].as_str().unwrap_or("");
        Some((code, stdout.to_owned(), stderr.to_owned()))
    }

    /// Returns the first configured `exec_failures` entry matching `command`.
    ///
    /// A match is a prefix relation: an entry matches when its `match` array is
    /// a leading segment of the in-container argv. The first entry wins.
    fn exec_failure(&self, command: &[String]) -> Option<(i32, String, String)> {
        let entries = self.value.get("exec_failures")?.as_array()?;
        for entry in entries {
            let Some(prefix) = entry["match"].as_array() else {
                continue;
            };
            if prefix.len() > command.len() {
                continue;
            }
            let matches = prefix
                .iter()
                .zip(command)
                .all(|(expected, actual)| expected.as_str() == Some(actual.as_str()));
            if !matches {
                continue;
            }
            let code = entry["exit_code"]
                .as_i64()
                .and_then(|code| i32::try_from(code).ok())
                .unwrap_or(1);
            let stdout = entry["stdout"].as_str().unwrap_or("").to_owned();
            let stderr = entry["stderr"].as_str().unwrap_or("").to_owned();
            return Some((code, stdout, stderr));
        }
        None
    }

    /// Returns the HTTP status a bound port should answer with.
    ///
    /// `http_status` maps a container name or its `dev.tessik.service` label to
    /// a status code, using the same matching rule as the other per-container
    /// scenario keys: the container name wins when both match. A missing key,
    /// an unknown container, or an unusable code answers `200`.
    fn http_status(&self, name: &str, service: Option<&str>) -> u16 {
        let Some(entries) = self.value.get("http_status").and_then(Value::as_object) else {
            return DEFAULT_HTTP_STATUS;
        };
        let lookup = if entries.contains_key(name) {
            Some(name)
        } else {
            service
        };
        lookup
            .and_then(|lookup| entries.get(lookup))
            .and_then(Value::as_u64)
            .and_then(|code| u16::try_from(code).ok())
            .unwrap_or(DEFAULT_HTTP_STATUS)
    }

    /// Reads a string array, defaulting to empty.
    fn string_list(&self, key: &str) -> Vec<String> {
        self.value
            .get(key)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Returns the preloaded stdout log lines for a container.
    fn log_lines(&self, name: &str, labels: &Map<String, Value>) -> Vec<String> {
        self.lines_for("log_lines", name, labels)
    }

    /// Returns the preloaded stderr log lines for a container.
    fn log_stderr_lines(&self, name: &str, labels: &Map<String, Value>) -> Vec<String> {
        self.lines_for("log_stderr_lines", name, labels)
    }

    /// Returns a scenario log list keyed by container name or service label.
    ///
    /// The container name wins when both name and label match.
    fn lines_for(&self, key: &str, name: &str, labels: &Map<String, Value>) -> Vec<String> {
        let Some(entries) = self.value.get(key).and_then(Value::as_object) else {
            return Vec::new();
        };
        let lookup = if entries.contains_key(name) {
            Some(name.to_owned())
        } else {
            labels
                .get("dev.tessik.service")
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        lookup
            .and_then(|lookup| entries.get(&lookup))
            .and_then(Value::as_array)
            .map(|lines| {
                lines
                    .iter()
                    .filter_map(|line| line.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Handles the `control` subcommands used by tests to steer the fake runtime.
///
/// Control commands never fail: they exist to steer or tear down a scenario,
/// so a missing container or an absent state directory is not an error.
fn control(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("crash") => with_optional_state(|state| control_crash(state, &args[1..])),
        Some("log") => with_optional_state(|state| control_log(state, &args[1..])),
        Some("cleanup") => with_optional_state(cleanup),
        _ => 0,
    }
}

/// Runs `body` with the state directory when configured, otherwise succeeds.
fn with_optional_state(body: impl FnOnce(&Path) -> i32) -> i32 {
    match state_dir() {
        Ok(state) => body(&state),
        Err(_) => 0,
    }
}

/// Simulates a crash for a container and appends the crash log line.
fn control_crash(state: &Path, args: &[String]) -> i32 {
    let Some(name) = args.first().map(String::as_str) else {
        return 0;
    };
    let Some(mut container) = load_container(state, name) else {
        return 0;
    };
    halt_holder(state, name, &container);
    container["status"] = json!(STATUS_EXITED);
    container["exit_code"] = json!(1);
    container["holder_pid"] = Value::Null;
    clear_ports(&mut container);
    append_log(&mut container, CRASH_LOG_LINE);
    let _ = write_json_atomic(&container_path(state, name), &container);
    0
}

/// Appends the remaining arguments to a container's log, joined by spaces.
fn control_log(state: &Path, args: &[String]) -> i32 {
    let Some(name) = args.first().map(String::as_str) else {
        return 0;
    };
    let Some(mut container) = load_container(state, name) else {
        return 0;
    };
    append_log(&mut container, &args[1..].join(" "));
    let _ = write_json_atomic(&container_path(state, name), &container);
    0
}

/// Stops every holder and marks every recorded container exited.
///
/// This is the leak-proofing teardown: it releases ports, drops holder pids,
/// and never reports an error, even with no state at all.
fn cleanup(state: &Path) -> i32 {
    let Ok(entries) = fs::read_dir(containers_dir(state)) else {
        return 0;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(name) = file_name.strip_suffix(".json") else {
            continue;
        };
        if name.ends_with(".ports") {
            continue;
        }
        let Some(mut container) = load_container(state, name) else {
            let _ = fs::remove_file(ports_path(state, name));
            let _ = fs::remove_file(stop_path(state, name));
            continue;
        };
        halt_holder(state, name, &container);
        container["status"] = json!(STATUS_EXITED);
        if container["exit_code"].is_null() {
            container["exit_code"] = json!(1);
        }
        container["holder_pid"] = Value::Null;
        clear_ports(&mut container);
        let _ = write_json_atomic(&container_path(state, name), &container);
    }
    0
}

/// Runs the hidden port holder until its container is stopped.
///
/// The holder binds one ephemeral loopback listener per declared container
/// port, publishes the assigned host ports atomically, then blocks until a
/// stop marker appears (or its lifetime cap expires). Every listener serves a
/// minimal HTTP/1.1 answer so an HTTP health probe can succeed or fail; a bare
/// TCP connect still succeeds and is simply closed. It closes the listeners
/// before deleting the port document, so an observer that sees the document
/// disappear is guaranteed the ports are already closed.
fn hold(args: &[String]) -> i32 {
    let (Some(state), Some(name)) = (args.first(), args.get(1)) else {
        return FAILURE_EXIT;
    };
    let state = PathBuf::from(state);
    let Some(container) = load_container(&state, name) else {
        return FAILURE_EXIT;
    };
    let service = container["labels"]["dev.tessik.service"]
        .as_str()
        .map(str::to_owned);

    let mut listeners = Vec::new();
    let mut bound = Vec::new();
    for container_port in declared_ports(&container) {
        let Ok(listener) = TcpListener::bind(("127.0.0.1", 0)) else {
            return FAILURE_EXIT;
        };
        // A nonblocking listener lets the holder keep polling its stop marker
        // while accepting every pending connection on each pass.
        if listener.set_nonblocking(true).is_err() {
            return FAILURE_EXIT;
        }
        let Ok(address) = listener.local_addr() else {
            return FAILURE_EXIT;
        };
        bound.push(json!({ "container": container_port, "host": address.port() }));
        listeners.push(listener);
    }
    if write_json_atomic(&ports_path(&state, name), &Value::Array(bound)).is_err() {
        return FAILURE_EXIT;
    }

    let stop = stop_path(&state, name);
    let deadline = Instant::now() + HOLDER_LIFETIME;
    while Instant::now() < deadline {
        if stop.exists() {
            break;
        }
        accept_pending(&listeners, name, service.as_deref());
        thread::sleep(HOLDER_POLL_INTERVAL);
    }

    drop(listeners);
    let _ = fs::remove_file(ports_path(&state, name));
    let _ = fs::remove_file(stop);
    0
}

/// Accepts every pending connection on each listener, serving it in a thread.
///
/// Serving on a separate thread keeps a client that connects without sending a
/// request from stalling the accept loop; that socket is closed once its
/// request read times out.
fn accept_pending(listeners: &[TcpListener], name: &str, service: Option<&str>) {
    for listener in listeners {
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    let name = name.to_owned();
                    let service = service.map(str::to_owned);
                    thread::spawn(move || serve_http(stream, &name, service.as_deref()));
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                // Would block means the backlog is drained; a listener-level
                // failure just ends this pass and the holder retries.
                Err(_) => break,
            }
        }
    }
}

/// Serves one connection with a minimal HTTP/1.1 response.
///
/// The request is read until the end of its header block. A client that sends
/// nothing (a bare TCP readiness probe) or a truncated request gets its socket
/// closed without a response. The scenario file is reloaded for every request,
/// so a test can change the answer while the holder runs.
fn serve_http(mut stream: TcpStream, name: &str, service: Option<&str>) {
    if stream
        .set_read_timeout(Some(HOLDER_REQUEST_TIMEOUT))
        .is_err()
    {
        return;
    }
    if !read_request_head(&mut stream) {
        return;
    }
    let status = Scenario::load().http_status(name, service);
    let body = if status == DEFAULT_HTTP_STATUS {
        "ok"
    } else {
        "unhealthy"
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}",
        reason = status_reason(status),
        length = body.len(),
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

/// Reads a connection until the end of its HTTP header block.
///
/// Returns `false` when the client closes first, sends nothing before the read
/// timeout, or overruns the request limit; the caller then closes the socket.
/// Reading is bounded so one stalled client cannot hold a socket indefinitely.
fn read_request_head(stream: &mut TcpStream) -> bool {
    let mut request = Vec::new();
    let mut chunk = [0u8; 1024];
    while request.len() < HOLDER_REQUEST_LIMIT {
        match stream.read(&mut chunk) {
            Ok(0) => return false,
            Ok(read) => {
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == &b"\r\n\r\n"[..]) {
                    return true;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            // Includes the read timeout: the client never sent a request.
            Err(_) => return false,
        }
    }
    false
}

/// Maps an HTTP status code to its canonical reason phrase.
fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Unknown",
    }
}

/// Runs `body` with the resolved state directory.
fn with_state(body: impl FnOnce(&Path) -> i32) -> i32 {
    match state_dir() {
        Ok(state) => body(&state),
        Err(code) => code,
    }
}

/// Resolves `FAKE_RUNTIME_STATE`, failing like a container engine when unset.
fn state_dir() -> Result<PathBuf, i32> {
    match env::var_os("FAKE_RUNTIME_STATE") {
        Some(state) => Ok(PathBuf::from(state)),
        None => Err(fail("FAKE_RUNTIME_STATE is not set")),
    }
}

/// Prints an engine-style error and returns the failure exit code.
fn fail(message: impl std::fmt::Display) -> i32 {
    eprintln!("Error: {message}");
    FAILURE_EXIT
}

/// Reads a JSON document, returning `None` when absent, empty, or malformed.
fn read_json(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    if text.trim().is_empty() {
        return None;
    }
    serde_json::from_str(&text).ok()
}

/// Reads a JSON object document, defaulting to an empty object.
fn read_object(path: &Path) -> Value {
    read_json(path)
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

/// Writes `value` to `path` atomically via a temporary sibling and a rename.
///
/// Concurrent readers therefore see either the previous document or the new
/// one, never a partially written file.
fn write_json_atomic(path: &Path, value: &Value) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension(format!("tmp.{}", std::process::id()));
    let bytes = serde_json::to_vec_pretty(value).expect("state document serializes");
    fs::write(temp.as_path(), bytes)?;
    fs::rename(temp, path)
}

/// Writes a state document, reporting a filesystem failure as an engine error.
fn store_json(path: &Path, value: &Value) -> i32 {
    match write_json_atomic(path, value) {
        Ok(()) => 0,
        Err(error) => fail(format!("failed to write state: {error}")),
    }
}

/// Returns the path of the network state document.
fn networks_path(state: &Path) -> PathBuf {
    state.join("networks.json")
}

/// Returns the path of the volume state document.
fn volumes_path(state: &Path) -> PathBuf {
    state.join("volumes.json")
}

/// Dispatches `network` subcommands.
fn network_command(state: &Path, args: &[String]) -> i32 {
    let path = networks_path(state);
    match args.first().map(String::as_str) {
        Some("create") => create_network(&path, &args[1..]),
        Some("rm") => remove_named(&path, "network", &args[1..]),
        _ => fail("usage: network create|rm ..."),
    }
}

/// Dispatches `volume` subcommands.
fn volume_command(state: &Path, args: &[String], scenario: &Scenario) -> i32 {
    let path = volumes_path(state);
    match args.first().map(String::as_str) {
        Some("create") => create_volume(&path, &args[1..], scenario),
        Some("inspect") => inspect_volume(&path, &args[1..]),
        Some("rm") => remove_named(&path, "volume", &args[1..]),
        _ => fail("usage: volume create|rm|inspect ..."),
    }
}

/// Creates a labeled network, rejecting a duplicate name.
fn create_network(path: &Path, args: &[String]) -> i32 {
    let Some(name) = last_positional(args) else {
        return fail("network name is required");
    };
    create_labeled(path, "network", name, args)
}

/// Creates a labeled volume, treating a duplicate name like Docker.
///
/// Creating an existing volume succeeds and prints its name, leaving the
/// stored record untouched. An engine keyed by lockfile state relies on that
/// idempotence: labels recorded by an earlier create must not be rewritten.
/// The `volume_create_conflicts` scenario switches to Podman's behaviour
/// instead: a duplicate name fails with exit 125 and an `already exists`
/// message, which the driver must tolerate.
fn create_volume(path: &Path, args: &[String], scenario: &Scenario) -> i32 {
    let Some(name) = last_positional(args) else {
        return fail("volume name is required");
    };
    let mut document = read_object(path);
    if document.get(name).is_some() {
        if scenario.flag("volume_create_conflicts") {
            return fail(format!(
                "volume with name {name} already exists: volume already exists"
            ));
        }
        println!("{name}");
        return 0;
    }
    document[name] = json!({ "labels": labels_object(args) });
    let code = store_json(path, &document);
    if code == 0 {
        println!("{name}");
    }
    code
}

/// Prints the Docker-compatible inspect document for one volume.
fn inspect_volume(path: &Path, args: &[String]) -> i32 {
    let Some(name) = last_positional(args) else {
        return fail("volume name is required");
    };
    let document = read_object(path);
    let Some(record) = document.get(name) else {
        return fail(format!("no such volume: {name}"));
    };
    let labels = record.get("labels").cloned().unwrap_or_else(|| json!({}));
    println!(
        "{}",
        json!([{ "Name": name, "Driver": "local", "Labels": labels }])
    );
    0
}

/// Records `<name>: {"labels": {...}}` in `path`, rejecting duplicates.
fn create_labeled(path: &Path, kind: &str, name: &str, args: &[String]) -> i32 {
    let mut document = read_object(path);
    if document.get(name).is_some() {
        return fail(format!("{kind} {name} already exists"));
    }
    let labels = labels_object(args);
    document[name] = json!({ "labels": labels });
    store_json(path, &document)
}

/// Removes a named network or volume, reporting a missing name like an engine.
fn remove_named(path: &Path, kind: &str, args: &[String]) -> i32 {
    let Some(name) = last_positional(args) else {
        return fail(format!("{kind} name is required"));
    };
    let mut document = read_object(path);
    let Some(object) = document.as_object_mut() else {
        return fail(format!("no such {kind}: {name}"));
    };
    if object.remove(name).is_none() {
        return fail(format!("no such {kind}: {name}"));
    }
    store_json(path, &document)
}

/// Collects `--label k=v` and `--label=k=v` pairs into a JSON object.
fn labels_object(args: &[String]) -> Value {
    let mut labels = Map::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--label" {
            if let Some(pair) = args.get(index + 1) {
                insert_pair(&mut labels, pair);
                index += 2;
                continue;
            }
        } else if let Some(pair) = arg.strip_prefix("--label=") {
            insert_pair(&mut labels, pair);
        }
        index += 1;
    }
    Value::Object(labels)
}

/// Inserts one `key=value` pair, ignoring malformed pairs.
fn insert_pair(labels: &mut Map<String, Value>, pair: &str) {
    if let Some((key, value)) = pair.split_once('=') {
        labels.insert(key.to_owned(), Value::String(value.to_owned()));
    }
}

/// Returns the last argument that is not a flag.
fn last_positional(args: &[String]) -> Option<&str> {
    args.iter()
        .rev()
        .find(|arg| !arg.starts_with('-'))
        .map(String::as_str)
}

/// Lifecycle status of a container that has never started.
const STATUS_CREATED: &str = "created";
/// Lifecycle status of a container whose holder is serving.
const STATUS_RUNNING: &str = "running";
/// Lifecycle status of a container that stopped or crashed.
const STATUS_EXITED: &str = "exited";

/// Returns the directory holding per-container state documents.
fn containers_dir(state: &Path) -> PathBuf {
    state.join("containers")
}

/// Returns the path of a container's state document.
fn container_path(state: &Path, name: &str) -> PathBuf {
    containers_dir(state).join(format!("{name}.json"))
}

/// Returns the path of a running container's bound-port document.
fn ports_path(state: &Path, name: &str) -> PathBuf {
    containers_dir(state).join(format!("{name}.ports.json"))
}

/// Loads a container record, `None` when absent or unreadable.
fn load_container(state: &Path, name: &str) -> Option<Value> {
    read_json(&container_path(state, name))
}

/// Creates a container record from the runtime's `create` arguments.
fn create_container(state: &Path, args: &[String], scenario: &Scenario) -> i32 {
    let mut name = None;
    let mut image = None;
    let mut command = Vec::new();
    let mut env = Map::new();
    let mut labels = Map::new();
    let mut network = None;
    let mut mounts = Vec::new();
    let mut ports = Vec::new();

    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if let Some(value) = arg.strip_prefix("--name=") {
            name = Some(value.to_owned());
            index += 1;
        } else if arg == "--name" {
            name = args.get(index + 1).cloned();
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--label=") {
            insert_pair(&mut labels, value);
            index += 1;
        } else if arg == "--label" {
            if let Some(value) = args.get(index + 1) {
                insert_pair(&mut labels, value);
            }
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--network=") {
            network = Some(value.to_owned());
            index += 1;
        } else if arg == "--network" {
            network = args.get(index + 1).cloned();
            index += 2;
        } else if arg == "-p" || arg == "--publish" {
            if let Some(value) = args.get(index + 1).and_then(|spec| parse_port_spec(spec)) {
                ports.push(json!({ "container": value, "host": Value::Null }));
            }
            index += 2;
        } else if let Some(spec) = arg.strip_prefix("--publish=") {
            if let Some(value) = parse_port_spec(spec) {
                ports.push(json!({ "container": value, "host": Value::Null }));
            }
            index += 1;
        } else if arg == "-v" {
            let Some(spec) = args.get(index + 1) else {
                return fail("invalid volume specification: <missing>");
            };
            match parse_volume_spec(spec) {
                Ok(mount) => mounts.push(mount),
                Err(message) => return fail(message),
            }
            index += 2;
        } else if arg == "-e" || arg == "--env" {
            if let Some(value) = args.get(index + 1) {
                insert_pair(&mut env, value);
            }
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--env=") {
            insert_pair(&mut env, value);
            index += 1;
        } else if arg == "-w" || arg == "--workdir" {
            // The working directory only matters to `exec`; it is not recorded.
            index += 2;
        } else if arg.starts_with('-') {
            index += 1;
        } else {
            image = Some(arg.to_owned());
            command = args[index + 1..].to_vec();
            break;
        }
    }

    let Some(name) = name else {
        return fail("container name is required");
    };
    if name.is_empty() || name.contains('/') || name == "." || name == ".." {
        return fail("invalid container name");
    }
    let Some(image) = image else {
        return fail("container image is required");
    };
    // A re-created name must not leave the previous holder running.
    if let Some(existing) = load_container(state, &name) {
        halt_holder(state, &name, &existing);
    }
    let logs = scenario.log_lines(&name, &labels);
    let document = json!({
        "name": name,
        "image": image,
        "command": command,
        "env": Value::Object(env),
        "labels": Value::Object(labels),
        "network": network.map_or(Value::Null, Value::String),
        "mounts": mounts,
        "ports": ports,
        "status": STATUS_CREATED,
        "exit_code": Value::Null,
        "logs": logs,
        "holder_pid": Value::Null
    });
    let code = store_json(&container_path(state, &name), &document);
    if code == 0 {
        println!("{name}");
    }
    code
}

/// Parses a `-p` publish spec into the declared container port.
///
/// The driver emits `127.0.0.1::<port>`; the last colon-delimited segment is
/// the container port, optionally followed by a `/tcp` protocol suffix.
fn parse_port_spec(spec: &str) -> Option<u16> {
    spec.rsplit(':').next()?.split('/').next()?.parse().ok()
}

/// Parses a `-v <source>:<target>` volume specification.
///
/// The split happens at the last colon so a source may contain colons. A
/// source starting with `/` is a bind mount; anything else is a named volume.
/// The target must be an absolute container path.
fn parse_volume_spec(spec: &str) -> Result<Value, String> {
    let invalid = || format!("invalid volume specification: {spec}");
    let Some((source, target)) = spec.rsplit_once(':') else {
        return Err(invalid());
    };
    if source.is_empty() || !target.starts_with('/') {
        return Err(invalid());
    }
    let kind = if source.starts_with('/') {
        "bind"
    } else {
        "volume"
    };
    Ok(json!({
        "kind": kind,
        "source": source,
        "target": target
    }))
}

/// Prints the Docker-compatible inspect document for one container.
fn inspect_container(state: &Path, args: &[String]) -> i32 {
    let Some(name) = last_positional(args) else {
        return fail("container name is required");
    };
    let Some(container) = load_container(state, name) else {
        return fail(format!("no such container: {name}"));
    };
    let document = json!([{
        "Name": container["name"],
        "State": {
            "Status": container["status"],
            "ExitCode": container["exit_code"],
            "Error": ""
        },
        "NetworkSettings": { "Ports": inspect_ports(&container) }
    }]);
    println!(
        "{}",
        serde_json::to_string(&document).expect("inspect document serializes")
    );
    0
}

/// Builds the `NetworkSettings.Ports` map, empty unless bound while running.
fn inspect_ports(container: &Value) -> Value {
    let mut ports = Map::new();
    if container["status"].as_str() != Some(STATUS_RUNNING) {
        return Value::Object(ports);
    }
    let Some(entries) = container["ports"].as_array() else {
        return Value::Object(ports);
    };
    for entry in entries {
        let (Some(container_port), Some(host_port)) =
            (entry["container"].as_u64(), entry["host"].as_u64())
        else {
            continue;
        };
        ports.insert(
            format!("{container_port}/tcp"),
            json!([{ "HostIp": "127.0.0.1", "HostPort": host_port.to_string() }]),
        );
    }
    Value::Object(ports)
}

/// How long a fresh holder may take to publish its bound ports.
const HOLDER_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a holder may live before giving up on its own.
const HOLDER_LIFETIME: Duration = Duration::from_secs(120);
/// How often a holder checks for its stop marker.
const HOLDER_POLL_INTERVAL: Duration = Duration::from_millis(20);
/// How long a stop waits for a holder to release its ports.
const HOLDER_STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// How often a stop re-checks for the released port document.
const HOLDER_STOP_POLL: Duration = Duration::from_millis(5);
/// How long the holder waits for a request head before closing a connection.
const HOLDER_REQUEST_TIMEOUT: Duration = Duration::from_millis(250);
/// Largest request head the holder buffers before closing a connection.
const HOLDER_REQUEST_LIMIT: usize = 8192;
/// The HTTP status a bound port answers with when the scenario is silent.
const DEFAULT_HTTP_STATUS: u16 = 200;
/// The log line a simulated crash appends to the container.
const CRASH_LOG_LINE: &str = "fake runtime: simulated crash";

/// Returns the path of a container's stop marker.
fn stop_path(state: &Path, name: &str) -> PathBuf {
    containers_dir(state).join(format!("{name}.stop"))
}

/// Returns the declared container ports of a record, in declaration order.
fn declared_ports(container: &Value) -> Vec<u16> {
    container["ports"]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| entry["container"].as_u64())
                .filter_map(|port| u16::try_from(port).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Reports whether a scenario list names this container by name or service.
fn scenario_matches(scenario: &Scenario, key: &str, name: &str, container: &Value) -> bool {
    let service = container["labels"]["dev.tessik.service"].as_str();
    scenario
        .string_list(key)
        .iter()
        .any(|entry| entry == name || Some(entry.as_str()) == service)
}

/// Appends one line to a container's log.
fn append_log(container: &mut Value, line: &str) {
    let entries = container["logs"]
        .as_array_mut()
        .expect("container record always holds a log array");
    entries.push(Value::String(line.to_owned()));
}

/// Clears every recorded host port, returning declarations to unbound.
fn clear_ports(container: &mut Value) {
    let Some(entries) = container["ports"].as_array_mut() else {
        return;
    };
    for entry in entries {
        entry["host"] = Value::Null;
    }
}

/// Copies the holder's published host ports onto the container record.
fn apply_bound_ports(container: &mut Value, bound: &Value) {
    let Some(bound_entries) = bound.as_array() else {
        return;
    };
    let Some(entries) = container["ports"].as_array_mut() else {
        return;
    };
    for entry in entries {
        let Some(container_port) = entry["container"].as_u64() else {
            continue;
        };
        if let Some(match_entry) = bound_entries
            .iter()
            .find(|candidate| candidate["container"].as_u64() == Some(container_port))
        {
            entry["host"] = match_entry["host"].clone();
        }
    }
}

/// Stops a container's holder and releases its ports.
///
/// The holder is signalled through a stop marker rather than a signal so the
/// emulator stays on std. The holder deletes that marker only after closing
/// every listener and deleting its port document, so waiting for the marker to
/// disappear both proves the ports are closed and cannot race the holder's
/// next poll.
fn halt_holder(state: &Path, name: &str, container: &Value) {
    let ports = ports_path(state, name);
    let marker = stop_path(state, name);
    if container["holder_pid"].as_u64().is_some() {
        let _ = fs::write(marker.as_path(), b"stop");
        let deadline = Instant::now() + HOLDER_STOP_TIMEOUT;
        while marker.exists() && Instant::now() < deadline {
            thread::sleep(HOLDER_STOP_POLL);
        }
    }
    let _ = fs::remove_file(ports);
    let _ = fs::remove_file(marker);
}

/// Starts a container, honouring start-failure, crash, and never-ready
/// scenarios.
///
/// A `start_failures` match fails the invocation like a real engine refusing
/// to start: the container record is left exactly as it was, so a caller can
/// observe that it was never marked running.
fn start_container(state: &Path, args: &[String], scenario: &Scenario) -> i32 {
    let Some(name) = last_positional(args) else {
        return fail("container name is required");
    };
    let Some(mut container) = load_container(state, name) else {
        return fail(format!("no such container: {name}"));
    };

    if scenario_matches(scenario, "start_failures", name, &container) {
        return fail(format!("failed to start container {name}: start failed"));
    }

    halt_holder(state, name, &container);
    container["holder_pid"] = Value::Null;
    clear_ports(&mut container);

    if scenario_matches(scenario, "crash_on_start", name, &container) {
        container["status"] = json!(STATUS_EXITED);
        container["exit_code"] = json!(1);
        append_log(&mut container, CRASH_LOG_LINE);
        return store_json(&container_path(state, name), &container);
    }

    let declared = declared_ports(&container);
    if declared.is_empty() || scenario_matches(scenario, "never_ready", name, &container) {
        container["status"] = json!(STATUS_RUNNING);
        container["exit_code"] = Value::Null;
        return store_json(&container_path(state, name), &container);
    }

    let ports = ports_path(state, name);
    let _ = fs::remove_file(ports.as_path());
    let _ = fs::remove_file(stop_path(state, name));
    let Ok(executable) = env::current_exe() else {
        return fail("port holder failed: cannot locate runtime binary");
    };
    let child = Command::new(executable)
        .args(["__hold", &state.to_string_lossy(), name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(error) => return fail(format!("port holder failed: {error}")),
    };

    let deadline = Instant::now() + HOLDER_TIMEOUT;
    loop {
        if let Some(bound) = read_json(&ports) {
            apply_bound_ports(&mut container, &bound);
            container["status"] = json!(STATUS_RUNNING);
            container["exit_code"] = Value::Null;
            container["holder_pid"] = json!(child.id());
            let code = store_json(&container_path(state, name), &container);
            if code != 0 {
                let _ = fs::write(stop_path(state, name), b"stop");
            }
            return code;
        }
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return fail("port holder failed"),
            Ok(None) => {}
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return fail("port holder failed");
        }
        thread::sleep(HOLDER_STOP_POLL);
    }
}

/// Stops a container, releasing its holder and recording a clean exit.
fn stop_container(state: &Path, args: &[String]) -> i32 {
    let Some(name) = last_positional(args) else {
        return fail("container name is required");
    };
    let Some(mut container) = load_container(state, name) else {
        return fail(format!("no such container: {name}"));
    };

    halt_holder(state, name, &container);
    container["status"] = json!(STATUS_EXITED);
    container["exit_code"] = json!(0);
    container["holder_pid"] = Value::Null;
    clear_ports(&mut container);
    store_json(&container_path(state, name), &container)
}

/// Force-removes a container, releasing its holder first.
fn remove_container(state: &Path, args: &[String]) -> i32 {
    let Some(name) = last_positional(args) else {
        return fail("container name is required");
    };
    let Some(container) = load_container(state, name) else {
        return fail(format!("no such container: {name}"));
    };

    halt_holder(state, name, &container);
    let _ = fs::remove_file(container_path(state, name));
    let _ = fs::remove_file(ports_path(state, name));
    0
}

/// Runs a command inside a running container, replaying a scripted failure.
fn exec_container(state: &Path, args: &[String], scenario: &Scenario) -> i32 {
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if matches!(arg, "-w" | "--workdir" | "-e" | "--env" | "--user" | "-u") {
            index += 2;
        } else if arg.starts_with('-') {
            index += 1;
        } else {
            break;
        }
    }
    let Some(name) = args.get(index).map(String::as_str) else {
        return fail("container name is required");
    };
    let command = &args[index + 1..];
    let Some(container) = load_container(state, name) else {
        return fail(format!("no such container: {name}"));
    };
    if container["status"].as_str() != Some(STATUS_RUNNING) {
        return fail(format!("container {name} is not running"));
    }

    match scenario.exec_failure(command) {
        Some((code, stdout, stderr)) => emit(code, &stdout, &stderr),
        None => 0,
    }
}

/// Writes captured process output verbatim and returns `code`.
fn emit(code: i32, stdout: &str, stderr: &str) -> i32 {
    let mut out = io::stdout();
    let _ = out.write_all(stdout.as_bytes());
    let _ = out.flush();
    let mut err = io::stderr();
    let _ = err.write_all(stderr.as_bytes());
    let _ = err.flush();
    code
}

/// Prints a container's stored stdout lines and its scenario stderr lines.
fn logs_container(state: &Path, args: &[String], scenario: &Scenario) -> i32 {
    let Some(name) = last_positional(args) else {
        return fail("container name is required");
    };
    let Some(container) = load_container(state, name) else {
        return fail(format!("no such container: {name}"));
    };
    if let Some(entries) = container["logs"].as_array() {
        let lines: Vec<&str> = entries.iter().filter_map(Value::as_str).collect();
        if !lines.is_empty() {
            println!("{}", lines.join("\n"));
        }
    }
    let empty = Map::new();
    let labels = container["labels"].as_object().unwrap_or(&empty);
    for line in scenario.log_stderr_lines(name, labels) {
        eprintln!("{line}");
    }
    0
}
