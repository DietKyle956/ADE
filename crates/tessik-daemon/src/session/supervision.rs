//! Background health supervision for live Sessions.
//!
//! Once a Session is live, one task per Service watches its container and its
//! health. A container that exited, or a ready Service whose HTTP health probe
//! stops answering with a 2xx/3xx status, is restarted with a bounded backoff.
//! Restarts are counted inside a sliding window: once a Service reaches the
//! configured threshold it is marked failed, its Session becomes degraded, and
//! that Service's task stops restarting it.
//!
//! Supervisors never hold the Session's asynchronous lifecycle lock across an
//! `.await`; they read [`Entry::is_ended`] to stop promptly after `session.end`
//! and publish the latest status whenever they change a Service.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tessik_protocol::{ServiceState, ServiceStatus, SessionState};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};

use crate::runtime::{ContainerStatus, Runtime};

use super::logs;
use super::provision::ServiceRun;
use super::readiness;
use super::registry::Entry;

/// Environment variable overriding every Service's health interval.
pub(crate) const HEALTH_INTERVAL_ENV: &str = "TESSIK_HEALTH_INTERVAL_MS";
/// Environment variable setting the restart threshold inside the window.
pub(crate) const RESTART_THRESHOLD_ENV: &str = "TESSIK_RESTART_THRESHOLD";
/// Environment variable setting the restart window, in milliseconds.
pub(crate) const RESTART_WINDOW_ENV: &str = "TESSIK_RESTART_WINDOW_MS";

/// Health interval used when neither the environment nor the Service declares one.
pub(crate) const DEFAULT_HEALTH_INTERVAL: Duration = Duration::from_secs(5);
/// Restarts allowed inside the window before a Service is failed.
pub(crate) const DEFAULT_RESTART_THRESHOLD: usize = 3;
/// Sliding window over which restarts count toward the threshold.
pub(crate) const DEFAULT_RESTART_WINDOW: Duration = Duration::from_secs(300);

/// Delay before the first restart; doubled for each subsequent restart.
const RESTART_BASE_DELAY: Duration = Duration::from_secs(1);
/// Upper bound on a restart backoff.
const MAX_RESTART_DELAY: Duration = Duration::from_secs(30);
/// Upper bound on one HTTP health request.
const HEALTH_TIMEOUT: Duration = Duration::from_millis(500);
/// How often a restarted Service's readiness is re-probed.
const READINESS_POLL: Duration = Duration::from_millis(50);
/// How often readiness checks whether the container exited underneath it.
const READINESS_EXIT_CHECK: Duration = Duration::from_millis(500);
/// Grace period granted to a health-failed container while stopping it.
pub(crate) const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// Daemon-wide supervision settings, read once when [`super::Sessions`] is built.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SupervisionSettings {
    /// When set, overrides both the default and every Service's interval.
    pub(crate) health_interval: Option<Duration>,
    /// Restarts allowed inside `restart_window`.
    pub(crate) restart_threshold: usize,
    /// Sliding window over which restarts count toward the threshold.
    pub(crate) restart_window: Duration,
}

impl Default for SupervisionSettings {
    fn default() -> Self {
        Self {
            health_interval: None,
            restart_threshold: DEFAULT_RESTART_THRESHOLD,
            restart_window: DEFAULT_RESTART_WINDOW,
        }
    }
}

impl SupervisionSettings {
    /// Parses the supervision settings from the daemon environment.
    ///
    /// A blank, unparsable, or zero value falls back to the documented default:
    /// a watcher always waits, and a Service is always restarted at least once.
    pub(crate) fn from_env() -> Self {
        let health_interval = std::env::var(HEALTH_INTERVAL_ENV)
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .filter(|millis| *millis > 0)
            .map(Duration::from_millis);
        let restart_threshold = std::env::var(RESTART_THRESHOLD_ENV)
            .ok()
            .and_then(|value| value.trim().parse::<usize>().ok())
            .filter(|threshold| *threshold > 0)
            .unwrap_or(DEFAULT_RESTART_THRESHOLD);
        let restart_window = std::env::var(RESTART_WINDOW_ENV)
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .filter(|millis| *millis > 0)
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_RESTART_WINDOW);
        Self {
            health_interval,
            restart_threshold,
            restart_window,
        }
    }
}

/// Spawns one supervision task per Service that is not already failed.
///
/// `runs` are consumed: after a successful create they are only needed by the
/// supervisors. The tasks stop themselves when the Session ends.
pub(crate) fn spawn(
    runtime: Arc<Runtime>,
    entry: Arc<Entry>,
    runs: Vec<ServiceRun>,
    log_dir: PathBuf,
    settings: SupervisionSettings,
    readiness_timeout: Duration,
) -> Vec<(String, JoinHandle<()>)> {
    runs.into_iter()
        .filter(|run| !run.failed)
        .map(|run| {
            let service = run.service.name.clone();
            let handle = spawn_one(
                Arc::clone(&runtime),
                Arc::clone(&entry),
                run,
                log_dir.clone(),
                settings,
                readiness_timeout,
            );
            (service, handle)
        })
        .collect()
}

/// Spawns the supervision task for one Service.
///
/// `service_restart` uses this to replace exactly the supervisor whose
/// Service it restarted, without disturbing the tasks watching every other
/// Service.
pub(crate) fn spawn_one(
    runtime: Arc<Runtime>,
    entry: Arc<Entry>,
    run: ServiceRun,
    log_dir: PathBuf,
    settings: SupervisionSettings,
    readiness_timeout: Duration,
) -> JoinHandle<()> {
    tokio::spawn(supervise(
        runtime,
        entry,
        run,
        log_dir,
        settings,
        readiness_timeout,
    ))
}

/// Why a Service is being restarted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trigger {
    /// The container exited or reported a status supervision cannot serve.
    Exit,
    /// A ready Service failed its HTTP health probe.
    Health,
}

/// How a readiness wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Readiness {
    /// The probe passed against freshly published ports.
    Ready,
    /// The readiness deadline expired while the container was still running.
    Timeout,
    /// The entry ended before the probe passed.
    Ended,
    /// The container exited while readiness was still pending.
    Exited,
}

/// Watches one Service until the Session ends or the Service is failed.
async fn supervise(
    runtime: Arc<Runtime>,
    entry: Arc<Entry>,
    mut run: ServiceRun,
    log_dir: PathBuf,
    settings: SupervisionSettings,
    readiness_timeout: Duration,
) {
    let configured = run
        .service
        .health
        .as_ref()
        .map(|health| Duration::from_secs(health.interval_seconds))
        .unwrap_or(DEFAULT_HEALTH_INTERVAL);
    let interval = settings
        .health_interval
        .unwrap_or(configured)
        .max(Duration::from_millis(1));
    // A restarted Service keeps the count its previous supervisor published.
    let mut restart_count: u32 = run.restart_count;
    let mut restarts: Vec<Instant> = Vec::new();
    let mut last_error: Option<String> = run.last_error.clone();

    loop {
        sleep(interval).await;
        if entry.is_ended() {
            return;
        }

        let state = match runtime.inspect_container(&run.container).await {
            Ok(state) => state,
            // A transient inspection failure says nothing about health; the
            // next poll retries.
            Err(_) => continue,
        };
        run.host_ports = state.ports.clone();

        let trigger = match state.status {
            ContainerStatus::Running => {
                if !run.ready {
                    match readiness::probe_run(&run).await {
                        Ok(()) => {
                            run.ready = true;
                            run.failed = false;
                            publish(
                                &entry,
                                &run,
                                ServiceState::Ready,
                                restart_count,
                                &last_error,
                            )
                            .await;
                        }
                        Err(detail) => last_error = Some(detail),
                    }
                    continue;
                }
                match health_failure(&run).await {
                    None => continue,
                    Some(detail) => {
                        last_error = Some(detail);
                        Trigger::Health
                    }
                }
            }
            ContainerStatus::Exited | ContainerStatus::Unknown(_) => {
                let code = state.exit_code.unwrap_or(-1);
                let captured = logs::capture(
                    &runtime,
                    &run.container,
                    &log_dir,
                    &run.service.name,
                    &mut run.log_seen,
                )
                .await;
                let tail = logs::tail(&captured);
                run.log_tail = tail.clone();
                last_error = Some(if tail.is_empty() {
                    format!("container exited with code {code}")
                } else {
                    format!("container exited with code {code}: {tail}")
                });
                Trigger::Exit
            }
            // A container that is not yet running (created or paused) has not
            // failed; the next poll re-checks it.
            ContainerStatus::Created | ContainerStatus::Paused => continue,
        };

        // Prune restarts that fell out of the sliding window, then stop before
        // restarting a Service that already used up its allowance.
        let now = Instant::now();
        restarts.retain(|started| now.duration_since(*started) < settings.restart_window);
        if restarts.len() >= settings.restart_threshold {
            run.ready = false;
            run.failed = true;
            publish(
                &entry,
                &run,
                ServiceState::Failed,
                restart_count,
                &last_error,
            )
            .await;
            return;
        }

        sleep(backoff(restarts.len())).await;
        if entry.is_ended() {
            return;
        }

        if trigger == Trigger::Health {
            // A health failure leaves the container running; stop it before
            // starting a fresh one so the restart is a real restart.
            let _ = runtime.stop_container(&run.container, STOP_TIMEOUT).await;
            if entry.is_ended() {
                return;
            }
        }

        // Publish the restart before starting the container: an `end` that
        // lands while the start is still running must already observe the
        // crash and the incremented count rather than the status from create.
        restart_count += 1;
        run.restart_count = restart_count;
        restarts.push(Instant::now());
        run.ready = false;
        run.failed = false;
        publish(
            &entry,
            &run,
            ServiceState::Starting,
            restart_count,
            &last_error,
        )
        .await;
        if entry.is_ended() {
            return;
        }

        if let Err(error) = runtime.start_container(&run.container).await {
            run.failed = true;
            last_error = Some(format!("restart failed: {error}"));
            publish(
                &entry,
                &run,
                ServiceState::Failed,
                restart_count,
                &last_error,
            )
            .await;
            return;
        }
        run.host_ports = match runtime.inspect_container(&run.container).await {
            Ok(state) => state.ports,
            Err(_) => Default::default(),
        };
        publish(
            &entry,
            &run,
            ServiceState::Starting,
            restart_count,
            &last_error,
        )
        .await;
        if entry.is_ended() {
            return;
        }

        // "Three restarts within five minutes mark the Service failed": the
        // restart that reaches the threshold is the last one this Service
        // gets. Prune first so a slow restart cannot fail a Service on a stale
        // timestamp from outside the window.
        let now = Instant::now();
        restarts.retain(|started| now.duration_since(*started) < settings.restart_window);
        if restarts.len() >= settings.restart_threshold {
            run.ready = false;
            run.failed = true;
            publish(
                &entry,
                &run,
                ServiceState::Failed,
                restart_count,
                &last_error,
            )
            .await;
            return;
        }

        match wait_ready(&runtime, &entry, &mut run, readiness_timeout).await {
            Readiness::Ready => {
                run.ready = true;
                publish(
                    &entry,
                    &run,
                    ServiceState::Ready,
                    restart_count,
                    &last_error,
                )
                .await;
            }
            Readiness::Timeout | Readiness::Exited => {
                // `wait_ready` records the failed probe on the run so the
                // status names why the restarted Service is not ready yet.
                if let Some(detail) = run.last_error.clone() {
                    last_error = Some(detail);
                }
                publish(
                    &entry,
                    &run,
                    ServiceState::Starting,
                    restart_count,
                    &last_error,
                )
                .await;
            }
            Readiness::Ended => return,
        }
    }
}

/// Returns the backoff delay before the next restart.
///
/// The first restart waits one second; each later restart doubles the delay up
/// to [`MAX_RESTART_DELAY`].
fn backoff(previous_restarts: usize) -> Duration {
    let exponent = u32::try_from(previous_restarts).unwrap_or(u32::MAX).min(5);
    (RESTART_BASE_DELAY * 2u32.pow(exponent)).min(MAX_RESTART_DELAY)
}

/// Polls a just-restarted Service until it is ready or `readiness_timeout` ends.
async fn wait_ready(
    runtime: &Runtime,
    entry: &Entry,
    run: &mut ServiceRun,
    readiness_timeout: Duration,
) -> Readiness {
    let deadline = Instant::now() + readiness_timeout;
    let mut last_exit_check: Option<Instant> = None;
    loop {
        if entry.is_ended() {
            return Readiness::Ended;
        }
        match readiness::probe_run(run).await {
            Ok(()) => return Readiness::Ready,
            Err(detail) => {
                run.last_error = Some(detail);
                // Inspecting spawns a runtime command, so a slow start polls
                // the probe frequently but only looks for an exited container
                // at a bounded cadence.
                let now = Instant::now();
                let due = match last_exit_check {
                    Some(at) => now.duration_since(at) >= READINESS_EXIT_CHECK,
                    None => true,
                };
                if due {
                    last_exit_check = Some(now);
                    if container_exited(runtime, &run.container).await {
                        return Readiness::Exited;
                    }
                }
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return Readiness::Timeout;
        }
        sleep((deadline - now).min(READINESS_POLL)).await;
    }
}

/// Reports whether a container has exited or reports an unknown status.
async fn container_exited(runtime: &Runtime, container: &str) -> bool {
    match runtime.inspect_container(container).await {
        Ok(state) => matches!(
            state.status,
            ContainerStatus::Exited | ContainerStatus::Unknown(_)
        ),
        Err(_) => false,
    }
}

/// Probes a Service's HTTP health path, returning a failure description.
///
/// `None` means the Service has no health path, published no probe port, or
/// answered with a healthy status. Health is only meaningful once a Service is
/// ready, so a missing endpoint is not reported as a failure.
async fn health_failure(run: &ServiceRun) -> Option<String> {
    let path = run.service.health.as_ref()?.http_path.as_ref()?;
    let endpoint = run.readiness_port?;
    let host_port = run.host_ports.get(&endpoint).copied()?;
    let path = if path.starts_with('/') {
        path.clone()
    } else {
        format!("/{path}")
    };
    match http_status(host_port, &path).await {
        Ok(status) if (200..400).contains(&status) => None,
        Ok(status) => Some(format!("health probe {path} returned status {status}")),
        Err(detail) => Some(format!("health probe {path} failed: {detail}")),
    }
}

/// Sends one HTTP/1.1 GET and returns the response status code.
async fn http_status(host_port: u16, path: &str) -> Result<u16, String> {
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{host_port}\r\nConnection: close\r\n\r\n");
    let exchange = async {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, host_port))
            .await
            .map_err(|error| format!("connect failed: {error}"))?;
        stream
            .write_all(request.as_bytes())
            .await
            .map_err(|error| format!("write failed: {error}"))?;
        stream
            .flush()
            .await
            .map_err(|error| format!("flush failed: {error}"))?;
        let mut buffer = [0u8; 512];
        let read = stream
            .read(&mut buffer)
            .await
            .map_err(|error| format!("read failed: {error}"))?;
        if read == 0 {
            return Err("empty response".to_owned());
        }
        let head = String::from_utf8_lossy(&buffer[..read]);
        let status_line = head.lines().next().unwrap_or_default();
        status_line
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse::<u16>().ok())
            .ok_or_else(|| format!("malformed status line {status_line:?}"))
    };
    match timeout(HEALTH_TIMEOUT, exchange).await {
        Ok(result) => result,
        Err(_) => Err(format!("timed out after {HEALTH_TIMEOUT:?}")),
    }
}

/// Publishes one Service's latest status and refreshes the Session state.
///
/// The registry lock is released before returning, so no await ever holds it.
async fn publish(
    entry: &Entry,
    run: &ServiceRun,
    state: ServiceState,
    restart_count: u32,
    last_error: &Option<String>,
) {
    let status = run.status_with(state, restart_count, last_error.clone());
    let mut guard = entry.lock().await;
    match guard
        .services
        .iter()
        .position(|existing| existing.name == status.name)
    {
        Some(index) => guard.services[index] = status,
        None => guard.services.push(status),
    }
    let next = session_state_of(&guard.services);
    if guard.session_state != next {
        guard.session_state = next;
    }
    drop(guard);
}

/// Derives a Session's state from its Services.
pub(crate) fn session_state_of(services: &[ServiceStatus]) -> SessionState {
    if services
        .iter()
        .any(|service| service.state == ServiceState::Failed)
    {
        SessionState::Degraded
    } else if services
        .iter()
        .all(|service| service.state == ServiceState::Ready)
    {
        SessionState::Ready
    } else {
        SessionState::Degraded
    }
}
