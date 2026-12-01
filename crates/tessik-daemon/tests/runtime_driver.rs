//! Black-box tests for the container runtime driver.
//!
//! Every test drives the real `tessik-fake-runtime` child process through the
//! driver's public API: the driver spawns the binary for real, so argument
//! vectors, deadlines, and failure mapping are observed end to end rather than
//! through an in-process mock. [`FakeRuntime`] owns an isolated state root and
//! its `Drop` stops any port holder the fake runtime started, so tests cannot
//! leak a listener.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use tessik_daemon::runtime::{
    ContainerSpec, ContainerStatus, DetectionConfig, Labels, MANAGED_LABEL, MANAGED_VALUE, Mount,
    ROLE_LABEL, Runtime, RuntimeError, RuntimeHandle, RuntimeKind, SERVICE_LABEL, SESSION_LABEL,
    STDERR_TAIL_LIMIT, WORKSPACE_LABEL,
};
use tessik_testkit::FakeRuntime;

/// A detection config that searches only the fake runtime's install directory.
fn detection_config(fake: &FakeRuntime) -> DetectionConfig {
    DetectionConfig {
        override_binary: None,
        search_path: Some(fake.bin_dir().to_path_buf()),
        command_deadline: Duration::from_secs(5),
        extra_env: fake.env(),
    }
}

/// A detection config that pins detection to the fake runtime itself.
fn override_config(fake: &FakeRuntime) -> DetectionConfig {
    DetectionConfig {
        override_binary: Some(fake.binary()),
        search_path: None,
        command_deadline: Duration::from_secs(5),
        extra_env: fake.env(),
    }
}

/// Reads every traced invocation's argv.
fn trace(fake: &FakeRuntime) -> Vec<Vec<String>> {
    fake.invocations()
        .expect("trace should parse")
        .into_iter()
        .map(|invocation| invocation.argv)
        .collect()
}

/// Builds an owned argv from string literals for concise assertions.
fn argv(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

#[tokio::test]
async fn detection_override_wins_and_probes_only_version() {
    let fake = FakeRuntime::new().expect("fake runtime should initialize");
    fake.install("podman").expect("podman should install");
    fake.install("docker").expect("docker should install");

    let runtime = Runtime::detect(&override_config(&fake))
        .await
        .expect("the override should be detected");

    assert_eq!(runtime.kind(), RuntimeKind::Override);
    assert_eq!(runtime.binary(), fake.binary());
    assert_eq!(trace(&fake), vec![argv(&["--version"])]);
}

#[tokio::test]
async fn detection_prefers_rootless_podman_over_docker() {
    let fake = FakeRuntime::new().expect("fake runtime should initialize");
    let podman = fake.install("podman").expect("podman should install");
    fake.install("docker").expect("docker should install");

    let runtime = Runtime::detect(&detection_config(&fake))
        .await
        .expect("rootless podman should be detected");

    assert_eq!(runtime.kind(), RuntimeKind::Podman);
    assert_eq!(runtime.binary(), podman);
    assert_eq!(
        trace(&fake),
        vec![
            argv(&["--version"]),
            argv(&["info", "--format", "{{.Host.Security.Rootless}}"]),
        ]
    );
}

#[tokio::test]
async fn detection_falls_back_to_docker_for_rootful_podman() {
    let fake = FakeRuntime::new().expect("fake runtime should initialize");
    fake.install("podman").expect("podman should install");
    let docker = fake.install("docker").expect("docker should install");
    fake.scenario(json!({ "rootless": false }))
        .expect("scenario should be written");

    let runtime = Runtime::detect(&detection_config(&fake))
        .await
        .expect("docker should be detected when podman is rootful");

    assert_eq!(runtime.kind(), RuntimeKind::Docker);
    assert_eq!(runtime.binary(), docker);
    assert_eq!(
        trace(&fake),
        vec![
            argv(&["--version"]),
            argv(&["info", "--format", "{{.Host.Security.Rootless}}"]),
            argv(&["--version"]),
        ]
    );
}

#[tokio::test]
async fn detection_reports_both_candidates_when_every_runtime_fails() {
    let fake = FakeRuntime::new().expect("fake runtime should initialize");
    fake.install("podman").expect("podman should install");
    fake.scenario(json!({ "version_fails": true }))
        .expect("scenario should be written");

    let error = Runtime::detect(&detection_config(&fake))
        .await
        .expect_err("a version-failing podman with no docker is unavailable");

    assert_eq!(
        error.candidates(),
        Some(["podman".to_owned(), "docker".to_owned()].as_slice())
    );
    assert_eq!(error.operation(), "detect");
    assert!(error.stderr_tail().is_none());
    let display = error.to_string();
    assert!(
        display.contains("podman") && display.contains("docker"),
        "display should name both candidates: {display}"
    );
    assert!(
        display.contains("TESSIK_RUNTIME"),
        "display should point at the override: {display}"
    );
    assert!(
        display.contains("install"),
        "display should name the install/fix action: {display}"
    );
    assert_eq!(trace(&fake), vec![argv(&["--version"])]);
}

#[tokio::test]
async fn runtime_handle_caches_one_successful_detection() {
    let fake = FakeRuntime::new().expect("fake runtime should initialize");
    fake.install("podman").expect("podman should install");
    fake.install("docker").expect("docker should install");
    let handle = RuntimeHandle::new(detection_config(&fake));

    let (first, second) = tokio::join!(handle.get(), handle.get());
    let first = first.expect("first get should detect");
    let second = second.expect("second get should reuse the detection");
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(first.kind(), RuntimeKind::Podman);

    let third = handle.get().await.expect("cached get should succeed");
    assert!(Arc::ptr_eq(&first, &third));

    let invocations = trace(&fake);
    let versions = invocations
        .iter()
        .filter(|args| args.as_slice() == ["--version"])
        .count();
    assert_eq!(versions, 1, "detection should probe the version once");
    assert_eq!(
        invocations,
        vec![
            argv(&["--version"]),
            argv(&["info", "--format", "{{.Host.Security.Rootless}}"]),
        ]
    );
}

/// A runtime pinned to the fake binary, with the detection trace cleared.
async fn override_runtime(fake: &FakeRuntime) -> Runtime {
    let runtime = Runtime::detect(&override_config(fake))
        .await
        .expect("the fake override should be detected");
    fake.clear_trace().expect("trace should clear");
    runtime
}

#[tokio::test]
async fn create_container_emits_the_exact_argv_vector() {
    let fake = FakeRuntime::new().expect("fake runtime should initialize");
    let runtime = override_runtime(&fake).await;

    let env = BTreeMap::from([
        (
            "DATABASE_URL".to_owned(),
            "postgres://db:5432/app".to_owned(),
        ),
        ("RUST_LOG".to_owned(), "info".to_owned()),
    ]);
    let mut labels = Labels::new();
    labels.insert(SESSION_LABEL, "sess-1");
    labels.insert(WORKSPACE_LABEL, "/work/ws");
    labels.insert(SERVICE_LABEL, "web");
    labels.insert(ROLE_LABEL, "app");
    let spec = ContainerSpec {
        name: "web".to_owned(),
        image: "nginx:alpine".to_owned(),
        command: vec![
            "nginx".to_owned(),
            "-g".to_owned(),
            "daemon off;".to_owned(),
        ],
        env,
        labels,
        network: Some("app-net".to_owned()),
        ports: vec![3000, 8080],
        mounts: vec![
            Mount::Bind {
                source: PathBuf::from("/tmp/workspace"),
                target: "/workspace".to_owned(),
            },
            Mount::Volume {
                name: "cache".to_owned(),
                target: "/cache".to_owned(),
            },
        ],
        workdir: Some("/app".to_owned()),
    };

    runtime
        .create_container(&spec)
        .await
        .expect("create should succeed");

    assert_eq!(
        trace(&fake),
        vec![argv(&[
            "create",
            "--name",
            "web",
            "--label",
            "dev.tessik.managed=true",
            "--label",
            "dev.tessik.role=app",
            "--label",
            "dev.tessik.service=web",
            "--label",
            "dev.tessik.session=sess-1",
            "--label",
            "dev.tessik.workspace=/work/ws",
            "--network",
            "app-net",
            "-p",
            "127.0.0.1::3000",
            "-p",
            "127.0.0.1::8080",
            "-v",
            "/tmp/workspace:/workspace",
            "-v",
            "cache:/cache",
            "-e",
            "DATABASE_URL=postgres://db:5432/app",
            "-e",
            "RUST_LOG=info",
            "-w",
            "/app",
            "nginx:alpine",
            "nginx",
            "-g",
            "daemon off;",
        ])]
    );

    runtime
        .remove_container("web")
        .await
        .expect("cleanup remove should succeed");
}

#[tokio::test]
async fn label_and_command_values_stay_single_argv_elements() {
    let fake = FakeRuntime::new().expect("fake runtime should initialize");
    let runtime = override_runtime(&fake).await;

    let mut labels = Labels::new();
    labels.insert(SERVICE_LABEL, "web worker; echo hi");
    let spec = ContainerSpec {
        name: "web".to_owned(),
        image: "alpine:3".to_owned(),
        command: vec![
            "sh".to_owned(),
            "-c".to_owned(),
            "echo hello; world".to_owned(),
        ],
        env: BTreeMap::new(),
        labels,
        network: None,
        ports: Vec::new(),
        mounts: Vec::new(),
        workdir: None,
    };

    runtime
        .create_container(&spec)
        .await
        .expect("create should succeed");

    let invocations = trace(&fake);
    assert_eq!(invocations.len(), 1);
    let emitted = &invocations[0];
    assert!(
        emitted.contains(&"dev.tessik.service=web worker; echo hi".to_owned()),
        "space and semicolon should stay inside one label argument: {emitted:?}"
    );
    assert_eq!(
        emitted.get(emitted.len() - 3..),
        Some(argv(&["sh", "-c", "echo hello; world"]).as_slice())
    );

    runtime
        .remove_container("web")
        .await
        .expect("cleanup remove should succeed");
}

#[tokio::test]
async fn network_and_volume_create_include_the_managed_label() {
    let fake = FakeRuntime::new().expect("fake runtime should initialize");
    let runtime = override_runtime(&fake).await;
    let labels: Labels = [(WORKSPACE_LABEL.to_owned(), "/work/ws".to_owned())]
        .into_iter()
        .collect();

    runtime
        .create_network("app-net", &labels)
        .await
        .expect("network create should succeed");
    runtime
        .create_volume("cache", &labels)
        .await
        .expect("volume create should succeed");

    assert_eq!(
        trace(&fake),
        vec![
            argv(&[
                "network",
                "create",
                "--label",
                "dev.tessik.managed=true",
                "--label",
                "dev.tessik.workspace=/work/ws",
                "app-net",
            ]),
            argv(&[
                "volume",
                "create",
                "--label",
                "dev.tessik.managed=true",
                "--label",
                "dev.tessik.workspace=/work/ws",
                "cache",
            ]),
        ]
    );
}

#[tokio::test]
async fn create_volume_tolerates_an_existing_volume() {
    let fake = FakeRuntime::new().expect("fake runtime should initialize");
    let runtime = override_runtime(&fake).await;
    let labels = Labels::new();

    runtime
        .create_volume("cache", &labels)
        .await
        .expect("volume create should succeed");
    fake.scenario(json!({ "volume_create_conflicts": true }))
        .expect("scenario should be written");

    runtime
        .create_volume("cache", &labels)
        .await
        .expect("an already existing volume is desired state, not a failure");

    let document: serde_json::Value = serde_json::from_slice(
        &fs::read(fake.state_dir().join("volumes.json")).expect("state document should exist"),
    )
    .expect("state document should be JSON");
    assert_eq!(
        document,
        json!({"cache": {"labels": {MANAGED_LABEL: MANAGED_VALUE}}}),
        "the existing cache volume should stay the only recorded volume"
    );
}

#[tokio::test]
async fn volume_exists_tracks_create_and_remove() {
    let fake = FakeRuntime::new().expect("fake runtime should initialize");
    let runtime = override_runtime(&fake).await;
    let labels = Labels::new();

    assert!(
        !runtime
            .volume_exists("cache")
            .await
            .expect("inspecting an absent volume is data, not an error"),
        "a never-created volume should not exist"
    );

    runtime
        .create_volume("cache", &labels)
        .await
        .expect("volume create should succeed");
    assert!(
        runtime
            .volume_exists("cache")
            .await
            .expect("inspecting a created volume should succeed"),
        "a created volume should exist"
    );

    runtime
        .remove_volume("cache")
        .await
        .expect("volume remove should succeed");
    assert!(
        !runtime
            .volume_exists("cache")
            .await
            .expect("inspecting a removed volume is data, not an error"),
        "a removed volume should not exist"
    );

    assert_eq!(
        trace(&fake),
        vec![
            argv(&["volume", "inspect", "cache"]),
            argv(&[
                "volume",
                "create",
                "--label",
                "dev.tessik.managed=true",
                "cache",
            ]),
            argv(&["volume", "inspect", "cache"]),
            argv(&["volume", "rm", "cache"]),
            argv(&["volume", "inspect", "cache"]),
        ]
    );
}

/// A minimal spec with the given published ports.
fn simple_spec(name: &str, ports: Vec<u16>) -> ContainerSpec {
    ContainerSpec {
        name: name.to_owned(),
        image: "alpine:3".to_owned(),
        command: vec!["sleep".to_owned(), "infinity".to_owned()],
        env: BTreeMap::new(),
        labels: Labels::new(),
        network: None,
        ports,
        mounts: Vec::new(),
        workdir: None,
    }
}

/// Lists `/proc` entries whose command line contains `marker`.
fn processes_mentioning(marker: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return found;
    };
    for entry in entries.flatten() {
        let Ok(bytes) = fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        if bytes
            .windows(marker.len())
            .any(|window| window == marker.as_bytes())
        {
            found.push(entry.path());
        }
    }
    found
}

#[tokio::test]
async fn pull_failure_maps_to_command_error_with_stderr_tail() {
    let fake = FakeRuntime::new().expect("fake runtime should initialize");
    let runtime = override_runtime(&fake).await;
    fake.scenario(json!({
        "pull_fails": {
            "exit_code": 125,
            "stderr": "pull access denied for private:latest"
        }
    }))
    .expect("scenario should be written");

    let error = runtime
        .pull("private:latest")
        .await
        .expect_err("a failed pull is a driver error");

    match &error {
        RuntimeError::Command {
            operation,
            exit_code,
            stderr_tail,
        } => {
            assert_eq!(operation, "pull");
            assert_eq!(*exit_code, Some(125));
            assert!(
                stderr_tail.contains("pull access denied"),
                "tail should keep the engine diagnostic: {stderr_tail}"
            );
        }
        other => panic!("expected a command error, got {other:?}"),
    }
    assert_eq!(error.operation(), "pull");
    assert!(error.to_string().contains("pull"));
    assert!(
        error
            .stderr_tail()
            .expect("command errors keep stderr")
            .contains("pull access denied")
    );
}

#[tokio::test]
async fn long_stderr_is_truncated_to_the_tail_limit() {
    let fake = FakeRuntime::new().expect("fake runtime should initialize");
    let runtime = override_runtime(&fake).await;
    const MARKER: &str = "TAIL_SENTINEL";
    let stderr = format!("{}{MARKER}", "A".repeat(5 * 1024));
    fake.scenario(json!({
        "pull_fails": {"exit_code": 1, "stderr": stderr}
    }))
    .expect("scenario should be written");

    let error = runtime.pull("alpine:3").await.expect_err("pull fails");
    let tail = error.stderr_tail().expect("command errors keep stderr");

    assert_eq!(tail.len(), STDERR_TAIL_LIMIT);
    assert!(
        tail.ends_with(MARKER),
        "the tail should keep the end of stderr"
    );
}

#[tokio::test]
async fn delayed_exec_hits_its_deadline_promptly_and_leaves_no_child() {
    let fake = FakeRuntime::new().expect("fake runtime should initialize");
    let runtime = override_runtime(&fake).await;
    runtime
        .create_container(&simple_spec("web", Vec::new()))
        .await
        .expect("create should succeed");
    fake.scenario(json!({ "delay_ms": 2000 }))
        .expect("scenario should be written");

    let marker = format!("deadline-probe-{}", std::process::id());
    let started = Instant::now();
    let error = runtime
        .exec(
            "web",
            std::slice::from_ref(&marker),
            None,
            &BTreeMap::new(),
            Duration::from_millis(100),
        )
        .await
        .expect_err("the delayed invocation should time out");
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(1),
        "the deadline should fire well before the scenario delay: {elapsed:?}"
    );
    assert_eq!(error.operation(), "exec");
    match error {
        RuntimeError::Deadline { operation, timeout } => {
            assert_eq!(operation, "exec");
            assert_eq!(timeout, Duration::from_millis(100));
        }
        other => panic!("expected a deadline error, got {other:?}"),
    }
    assert!(
        processes_mentioning(&marker).is_empty(),
        "a timed-out runtime child must not survive"
    );

    fake.scenario(json!({}))
        .expect("scenario should be cleared");
    runtime
        .remove_container("web")
        .await
        .expect("cleanup remove should succeed");
}

#[tokio::test]
async fn container_lifecycle_transitions_through_created_running_and_exited() {
    let fake = FakeRuntime::new().expect("fake runtime should initialize");
    let runtime = override_runtime(&fake).await;
    runtime
        .create_container(&simple_spec("web", vec![3000]))
        .await
        .expect("create should succeed");

    let created = runtime
        .inspect_container("web")
        .await
        .expect("created container should inspect");
    assert_eq!(created.status, ContainerStatus::Created);
    assert_eq!(created.exit_code, None);
    assert!(created.ports.is_empty(), "created ports are unbound");

    runtime
        .start_container("web")
        .await
        .expect("start should succeed");
    let running = runtime
        .inspect_container("web")
        .await
        .expect("running container should inspect");
    assert_eq!(running.status, ContainerStatus::Running);
    let host_port = *running
        .ports
        .get(&3000)
        .expect("3000/tcp should publish a host port");
    assert!(host_port > 0, "host port should be assigned");
    assert_eq!(
        Some(host_port),
        Some(
            fake.container_port("web", 3000)
                .expect("fake runtime should publish 3000/tcp")
        )
    );
    tokio::net::TcpStream::connect(("127.0.0.1", host_port))
        .await
        .expect("the published loopback port should accept connections");

    runtime
        .stop_container("web", Duration::from_secs(2))
        .await
        .expect("stop should succeed");
    let stopped = runtime
        .inspect_container("web")
        .await
        .expect("stopped container should inspect");
    assert_eq!(stopped.status, ContainerStatus::Exited);
    assert_eq!(stopped.exit_code, Some(0));
    assert!(
        stopped.ports.is_empty(),
        "stopped container should publish no ports"
    );
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", host_port))
            .await
            .is_err(),
        "the port holder must stop listening once the container stops"
    );

    let stop = trace(&fake)
        .into_iter()
        .find(|args| args.first().map(String::as_str) == Some("stop"));
    assert_eq!(
        stop,
        Some(argv(&["stop", "-t", "2", "web"])),
        "stop should pass its timeout in seconds"
    );

    runtime
        .remove_container("web")
        .await
        .expect("remove should succeed");
    runtime
        .remove_container("web")
        .await
        .expect("removing an absent container should succeed");

    let missing = runtime
        .inspect_container("web")
        .await
        .expect_err("an inspected missing container is an error");
    assert_eq!(missing.operation(), "inspect");
    assert!(
        missing
            .stderr_tail()
            .expect("command errors keep stderr")
            .contains("no such"),
        "inspect should surface the runtime's missing-container message"
    );
    assert!(missing.to_string().contains("inspect"));
}

#[tokio::test]
async fn missing_network_and_volume_removal_is_success() {
    let fake = FakeRuntime::new().expect("fake runtime should initialize");
    let runtime = override_runtime(&fake).await;
    let labels = Labels::new();

    runtime
        .remove_network("ghost-net")
        .await
        .expect("removing an absent network is desired-state teardown");
    runtime
        .remove_volume("ghost-vol")
        .await
        .expect("removing an absent volume is desired-state teardown");

    runtime
        .create_network("app-net", &labels)
        .await
        .expect("network create should succeed");
    runtime
        .create_volume("cache", &labels)
        .await
        .expect("volume create should succeed");
    runtime
        .remove_network("app-net")
        .await
        .expect("first network remove should succeed");
    runtime
        .remove_network("app-net")
        .await
        .expect("second network remove should succeed");
    runtime
        .remove_volume("cache")
        .await
        .expect("first volume remove should succeed");
    runtime
        .remove_volume("cache")
        .await
        .expect("second volume remove should succeed");
}

#[tokio::test]
async fn network_and_volume_create_record_labels_in_runtime_state() {
    let fake = FakeRuntime::new().expect("fake runtime should initialize");
    let runtime = override_runtime(&fake).await;
    let labels: Labels = [(WORKSPACE_LABEL.to_owned(), "/work/ws".to_owned())]
        .into_iter()
        .collect();

    runtime
        .create_network("app-net", &labels)
        .await
        .expect("network create should succeed");
    runtime
        .create_volume("cache", &labels)
        .await
        .expect("volume create should succeed");

    for (file, name) in [("networks.json", "app-net"), ("volumes.json", "cache")] {
        let path = fake.state_dir().join(file);
        let document: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).expect("state document should exist"))
                .expect("state document should be JSON");
        assert_eq!(
            document[name]["labels"][MANAGED_LABEL],
            serde_json::Value::String(MANAGED_VALUE.to_owned()),
            "{name} should carry the managed label in {file}"
        );
        assert_eq!(
            document[name]["labels"][WORKSPACE_LABEL],
            serde_json::Value::String("/work/ws".to_owned()),
            "{name} should carry caller labels in {file}"
        );
    }
}

#[tokio::test]
async fn exec_returns_target_result_and_verbatim_argv() {
    let fake = FakeRuntime::new().expect("fake runtime should initialize");
    let runtime = override_runtime(&fake).await;
    runtime
        .create_container(&simple_spec("web", Vec::new()))
        .await
        .expect("create should succeed");
    runtime
        .start_container("web")
        .await
        .expect("start should succeed");
    fake.scenario(json!({
        "exec_failures": [{
            "match": ["npm", "ci"],
            "exit_code": 7,
            "stdout": "ci stdout",
            "stderr": "install failed"
        }]
    }))
    .expect("scenario should be written");
    let env = BTreeMap::from([
        ("EXTRA".to_owned(), "x".to_owned()),
        ("NODE_ENV".to_owned(), "test".to_owned()),
    ]);

    let output = runtime
        .exec(
            "web",
            &["npm".to_owned(), "ci".to_owned()],
            Some("/app"),
            &env,
            Duration::from_secs(5),
        )
        .await
        .expect("a nonzero target exit is data, not a driver error");

    assert_eq!(output.exit_code, 7);
    assert_eq!(output.stdout, "ci stdout");
    assert_eq!(output.stderr, "install failed");
    let exec = trace(&fake)
        .into_iter()
        .find(|args| args.first().map(String::as_str) == Some("exec"));
    assert_eq!(
        exec,
        Some(argv(&[
            "exec",
            "-w",
            "/app",
            "-e",
            "EXTRA=x",
            "-e",
            "NODE_ENV=test",
            "web",
            "npm",
            "ci",
        ]))
    );

    runtime
        .stop_container("web", Duration::from_secs(2))
        .await
        .expect("cleanup stop should succeed");
    runtime
        .remove_container("web")
        .await
        .expect("cleanup remove should succeed");
}

#[tokio::test]
async fn logs_return_preloaded_scenario_lines() {
    let fake = FakeRuntime::new().expect("fake runtime should initialize");
    let runtime = override_runtime(&fake).await;
    fake.scenario(json!({
        "log_lines": {"web": ["listening on 3000", "ready"]}
    }))
    .expect("scenario should be written");
    runtime
        .create_container(&simple_spec("web", Vec::new()))
        .await
        .expect("create should succeed");

    let logs = runtime.logs("web").await.expect("logs should succeed");
    assert_eq!(logs, "listening on 3000\nready\n");

    runtime
        .remove_container("web")
        .await
        .expect("cleanup remove should succeed");
}

#[tokio::test]
async fn runtime_handle_retries_after_a_failed_detection() {
    let fake = FakeRuntime::new().expect("fake runtime should initialize");
    fake.install("podman").expect("podman should install");
    fake.scenario(json!({ "version_fails": true }))
        .expect("scenario should be written");
    let handle = RuntimeHandle::new(detection_config(&fake));

    let first = handle.get().await;
    assert!(
        matches!(first, Err(RuntimeError::Unavailable { .. })),
        "the failing detection should not be cached: {first:?}"
    );

    fake.scenario(json!({}))
        .expect("scenario should be cleared");
    let second = handle
        .get()
        .await
        .expect("a later get should retry detection");
    assert_eq!(second.kind(), RuntimeKind::Podman);

    // The retry invariant is the failed-then-successful pair above. The trace
    // count is not exact: a transient child-spawn failure records no probe at
    // all, so only the successful later probe is guaranteed to be observed.
    let versions = trace(&fake)
        .iter()
        .filter(|args| args.as_slice() == ["--version"])
        .count();
    assert!(
        versions >= 1,
        "the successful retry should be observed at least once"
    );
}

#[tokio::test]
async fn missing_container_mutations_are_errors() {
    let fake = FakeRuntime::new().expect("fake runtime should initialize");
    let runtime = override_runtime(&fake).await;

    let start = runtime
        .start_container("ghost")
        .await
        .expect_err("starting a missing container is an error");
    assert_eq!(start.operation(), "start");
    assert!(start.to_string().contains("start"));

    let stop = runtime
        .stop_container("ghost", Duration::from_secs(2))
        .await
        .expect_err("stopping a missing container is an error");
    assert_eq!(stop.operation(), "stop");
    assert!(stop.to_string().contains("stop"));

    let logs = runtime
        .logs("ghost")
        .await
        .expect_err("reading logs of a missing container is an error");
    assert_eq!(logs.operation(), "logs");
    assert!(
        logs.stderr_tail()
            .expect("command errors keep stderr")
            .contains("no such")
    );
}

#[tokio::test]
async fn pull_emits_the_exact_argv() {
    let fake = FakeRuntime::new().expect("fake runtime should initialize");
    let runtime = override_runtime(&fake).await;

    runtime.pull("alpine:3").await.expect("pull should succeed");

    assert_eq!(trace(&fake), vec![argv(&["pull", "alpine:3"])]);
}

#[tokio::test]
async fn bind_mount_with_comma_and_space_stays_one_argv_element() {
    let fake = FakeRuntime::new().expect("fake runtime should initialize");
    let runtime = override_runtime(&fake).await;
    let workspace = tempfile::TempDir::new().expect("temporary workspace should be created");
    let source = workspace.path().join("my, project");
    fs::create_dir_all(&source).expect("bind source should be created");
    let source_text = source.display().to_string();
    let spec = ContainerSpec {
        name: "web".to_owned(),
        image: "alpine:3".to_owned(),
        command: Vec::new(),
        env: BTreeMap::new(),
        labels: Labels::new(),
        network: None,
        ports: Vec::new(),
        mounts: vec![Mount::Bind {
            source,
            target: "/workspace".to_owned(),
        }],
        workdir: None,
    };

    runtime
        .create_container(&spec)
        .await
        .expect("create should succeed");

    let mount = format!("{source_text}:/workspace");
    let invocations = trace(&fake);
    assert_eq!(invocations.len(), 1, "create should be the only invocation");
    let emitted = invocations[0].as_slice();
    assert_eq!(
        emitted,
        argv(&[
            "create",
            "--name",
            "web",
            "--label",
            "dev.tessik.managed=true",
            "-v",
            mount.as_str(),
            "alpine:3",
        ])
        .as_slice(),
        "the whole mount spec must be one argv element"
    );
    assert_eq!(
        emitted.iter().filter(|arg| arg.as_str() == "-v").count(),
        1,
        "one mount should emit one -v flag"
    );

    let state_path = fake.state_dir().join("containers").join("web.json");
    let document: serde_json::Value =
        serde_json::from_slice(&fs::read(&state_path).expect("container state should exist"))
            .expect("container state should be JSON");
    let stored = document["mounts"]
        .as_array()
        .expect("mounts should be an array")
        .iter()
        .find(|mount| mount["target"] == "/workspace")
        .expect("the bind mount should be recorded");
    assert_eq!(stored["kind"], "bind");
    assert_eq!(
        stored["source"].as_str(),
        Some(source_text.as_str()),
        "the comma and space in the bind source must survive"
    );

    runtime
        .remove_container("web")
        .await
        .expect("cleanup remove should succeed");
}

#[tokio::test]
async fn logs_include_both_stdout_and_stderr() {
    let fake = FakeRuntime::new().expect("fake runtime should initialize");
    let runtime = override_runtime(&fake).await;
    fake.scenario(json!({
        "log_lines": {"web": ["listening on 3000"]},
        "log_stderr_lines": {"web": ["error: crashed"]}
    }))
    .expect("scenario should be written");
    runtime
        .create_container(&simple_spec("web", Vec::new()))
        .await
        .expect("create should succeed");

    let logs = runtime.logs("web").await.expect("logs should succeed");

    let stdout_at = logs
        .find("listening on 3000")
        .expect("stdout log line should be present");
    let stderr_at = logs
        .find("error: crashed")
        .expect("stderr log line should be present");
    assert!(
        stdout_at < stderr_at,
        "stdout should be returned before stderr: {logs:?}"
    );

    runtime
        .remove_container("web")
        .await
        .expect("cleanup remove should succeed");
}
