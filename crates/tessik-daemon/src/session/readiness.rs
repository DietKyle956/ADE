//! TCP readiness probing for a Session's Services.
//!
//! Every Service that declares a probe port must accept a loopback connection
//! before the Session is ready. Services without a probe port are ready as
//! soon as their container started. Probes repeat every
//! [`PROBE_INTERVAL`] until every Service is ready or the Session's readiness
//! deadline expires; the last failure is kept for the degraded result.

use std::net::Ipv4Addr;
use std::time::Duration;

use tokio::net::TcpStream;
use tokio::time::{Instant, sleep, timeout};

use crate::runtime::{ContainerStatus, Runtime};

use super::provision::ServiceRun;

/// How often a not-yet-ready Service is probed.
const PROBE_INTERVAL: Duration = Duration::from_millis(50);

/// Upper bound on one loopback connection attempt.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(250);

/// Probes every Service until all are ready or `readiness_timeout` expires.
///
/// A Service is ready when it has no probe port, or when its probe port's
/// published host port accepts a connection. A declared probe port that the
/// container did not publish counts as a failed probe.
pub(crate) async fn wait_until_ready(services: &mut [ServiceRun], readiness_timeout: Duration) {
    let deadline = Instant::now() + readiness_timeout;
    loop {
        let mut all_ready = true;
        for run in services.iter_mut() {
            if run.ready {
                continue;
            }
            let Some(port) = run.readiness_port else {
                run.ready = true;
                run.last_error = None;
                continue;
            };
            let Some(host_port) = run.host_ports.get(&port).copied() else {
                all_ready = false;
                run.last_error = Some(format!(
                    "service `{}` published no host port for {port}/tcp",
                    run.service.name
                ));
                continue;
            };
            match probe(host_port).await {
                Ok(()) => {
                    run.ready = true;
                    run.last_error = None;
                }
                Err(detail) => {
                    all_ready = false;
                    run.last_error = Some(detail);
                }
            }
        }
        if all_ready {
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        sleep((deadline - now).min(PROBE_INTERVAL)).await;
    }
}

/// Marks not-ready Services whose container has exited as failed.
///
/// A Service still not ready after the readiness deadline may simply be slow,
/// or its container may have crashed. One inspect per not-ready Service
/// distinguishes the two: an exited (or unrecognized) container reports
/// `failed` and records the exit code alongside the last probe error, while a
/// running container stays `starting`. An inspection failure leaves the
/// Service starting, since readiness already bounded the wait.
pub(crate) async fn report_exited(runtime: &Runtime, services: &mut [ServiceRun]) {
    for run in services.iter_mut().filter(|run| !run.ready) {
        let Ok(state) = runtime.inspect_container(&run.container).await else {
            continue;
        };
        if !matches!(
            state.status,
            ContainerStatus::Exited | ContainerStatus::Unknown(_)
        ) {
            continue;
        }
        run.failed = true;
        let code = state.exit_code.unwrap_or(-1);
        let exited = format!("container exited with code {code}");
        run.last_error = Some(match run.last_error.take() {
            Some(probe) => format!("{exited}: {probe}"),
            None => exited,
        });
    }
}

/// Reports whether a loopback connection to `host_port` succeeds.
async fn probe(host_port: u16) -> Result<(), String> {
    let address = (Ipv4Addr::LOCALHOST, host_port);
    match timeout(CONNECT_TIMEOUT, TcpStream::connect(address)).await {
        Ok(Ok(_stream)) => Ok(()),
        Ok(Err(error)) => Err(format!("tcp probe 127.0.0.1:{host_port} failed: {error}")),
        Err(_) => Err(format!("tcp probe 127.0.0.1:{host_port} timed out")),
    }
}
