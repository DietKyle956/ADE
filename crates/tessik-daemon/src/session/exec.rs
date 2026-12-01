//! The `exec` Tool: one command in a Session's app container.
//!
//! `exec` validates and decodes its arguments in the protocol crate before it
//! reaches this module. The Session must be live; the app container is
//! inspected first so a removed or stopped container reports `exec_failed`
//! instead of surfacing the runtime's exit status as the command's own. The
//! lifecycle lock is dropped before the runtime call, so a long command never
//! blocks `session.end`.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::json;
use tessik_protocol::{
    EXEC_FAILED, ExecData, ExecParams, Outcome, SessionId, ToolError, UNKNOWN_SESSION,
};

use crate::runtime::ContainerStatus;

use super::Sessions;
use super::registry::Phase;

impl Sessions {
    /// Runs one command inside a Session's app container.
    ///
    /// A missing or ended Session reports `unknown_session`; a Session that is
    /// not live (still provisioning, or torn down after a failure) reports
    /// `exec_failed`. A runtime that cannot be reached, a container that is
    /// not running, and a spawn, deadline, or I/O failure are all
    /// `exec_failed`; a command that completes with a nonzero exit is a
    /// successful call carrying that exit code.
    pub async fn exec(&self, session_id: SessionId, params: &ExecParams) -> Outcome<ExecData> {
        let Some(entry) = self.inner.registry.get(&session_id) else {
            return Outcome::error(unknown_session(session_id));
        };

        // Read the target under the lifecycle lock, then drop it: a long
        // command must not keep `session.end` waiting on the entry.
        let (app_container, default_working_dir) = {
            let state = entry.lock().await;
            match state.phase {
                Phase::Ended => return Outcome::error(unknown_session(session_id)),
                Phase::Live => {}
                Phase::Provisioning | Phase::Failed => {
                    return Outcome::error(exec_failed(session_id, "session is not live"));
                }
            }
            let (app_container, working_dir) = entry.exec_target();
            (app_container.to_owned(), working_dir.to_owned())
        };
        let working_dir = params
            .working_dir
            .as_deref()
            .unwrap_or(default_working_dir.as_str());

        let runtime = match self.inner.runtime.get().await {
            Ok(runtime) => runtime,
            Err(error) => {
                return Outcome::error(exec_failed(session_id, error.to_string()));
            }
        };

        // Inspect before executing so a removed or stopped app container is an
        // `exec_failed`, not a command exit code reported by the runtime.
        match runtime.inspect_container(&app_container).await {
            Ok(state) if state.status == ContainerStatus::Running => {}
            Ok(state) => {
                return Outcome::error(exec_failed(
                    session_id,
                    format!("container {app_container} is {}", describe(&state.status)),
                ));
            }
            Err(error) => {
                return Outcome::error(exec_failed(
                    session_id,
                    format!("container {app_container} could not be inspected: {error}"),
                ));
            }
        }

        match runtime
            .exec(
                &app_container,
                &params.argv(),
                Some(working_dir),
                &BTreeMap::new(),
                Duration::from_millis(params.timeout_ms),
            )
            .await
        {
            Ok(output) => Outcome::ok(ExecData::bounded(
                output.exit_code,
                output.stdout,
                output.stderr,
            )),
            Err(error) => Outcome::error(exec_failed(
                session_id,
                format!("container {app_container}: {error}"),
            )),
        }
    }
}

/// Builds the `unknown_session` Tool error.
fn unknown_session(session_id: SessionId) -> ToolError {
    ToolError::with_data(
        UNKNOWN_SESSION,
        format!("unknown session: {session_id}"),
        json!({ "session_id": session_id.to_string() }),
    )
}

/// Builds the `exec_failed` Tool error for one Session.
fn exec_failed(session_id: SessionId, detail: impl Into<String>) -> ToolError {
    let detail = detail.into();
    ToolError::with_data(
        EXEC_FAILED,
        format!("exec failed for session {session_id}: {detail}"),
        json!({ "session_id": session_id.to_string(), "detail": detail }),
    )
}

/// Renders a container status for a failure detail.
fn describe(status: &ContainerStatus) -> String {
    match status {
        ContainerStatus::Created => "created".to_owned(),
        ContainerStatus::Running => "running".to_owned(),
        ContainerStatus::Exited => "exited".to_owned(),
        ContainerStatus::Paused => "paused".to_owned(),
        ContainerStatus::Unknown(status) => format!("in an unknown state ({status})"),
    }
}
