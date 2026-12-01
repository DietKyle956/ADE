//! The `exec` Tool contract: argument validation and bounded output.
//!
//! `exec` runs one command inside a Session's app container. Its input is
//! validated here, before the daemon touches a runtime, so every surface
//! rejects the same malformed calls with the same [`ExecArgumentError`]. The
//! result carries bounded stdout and stderr tails so a chatty command cannot
//! flood the wire.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Default `exec` deadline, in milliseconds.
pub const DEFAULT_EXEC_TIMEOUT_MS: u64 = 120_000;

/// Nominal largest stdout or stderr tail, in bytes, an `exec` result carries.
///
/// A longer stream is cut near its final [`EXEC_TAIL_LIMIT`] bytes, moved back
/// to the nearest UTF-8 character boundary (so a clipped tail can keep up to
/// three extra bytes), and prefixed with an explicit truncation marker.
pub const EXEC_TAIL_LIMIT: usize = 4096;

/// Argument names accepted by `exec`.
const KNOWN_ARGUMENTS: [&str; 4] = ["command", "args", "working_dir", "timeout_ms"];

/// Arguments of the `exec` Tool, validated from the raw JSON object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecParams {
    /// Command to run.
    pub command: String,
    /// Arguments passed to the command.
    pub args: Vec<String>,
    /// Working directory, or `None` for the Workspace setup working directory.
    pub working_dir: Option<String>,
    /// Command deadline in milliseconds.
    pub timeout_ms: u64,
}

impl ExecParams {
    /// Decodes and validates the `arguments` object of an `exec` call.
    ///
    /// # Errors
    ///
    /// Returns the first invalid argument: unknown keys, then `command`,
    /// `args`, `working_dir`, and `timeout_ms`, in that order.
    pub fn from_arguments(value: &Value) -> Result<Self, ExecArgumentError> {
        let object = value
            .as_object()
            .ok_or_else(|| ExecArgumentError::new("arguments", "must be an object"))?;

        let unknown = object
            .keys()
            .map(String::as_str)
            .filter(|name| !KNOWN_ARGUMENTS.contains(name))
            .min();
        if let Some(unknown) = unknown {
            return Err(ExecArgumentError::new(unknown, "unknown argument"));
        }

        let command = match object.get("command") {
            None => return Err(ExecArgumentError::new("command", "is required")),
            Some(Value::String(command)) if command.is_empty() => {
                return Err(ExecArgumentError::new("command", "must not be empty"));
            }
            Some(Value::String(command)) => command.clone(),
            Some(_) => return Err(ExecArgumentError::new("command", "must be a string")),
        };

        let args = match object.get("args") {
            None => Vec::new(),
            Some(Value::Array(items)) => {
                let mut args = Vec::with_capacity(items.len());
                for item in items {
                    let Some(arg) = item.as_str() else {
                        return Err(ExecArgumentError::new(
                            "args",
                            "must be an array of strings",
                        ));
                    };
                    args.push(arg.to_owned());
                }
                args
            }
            Some(_) => {
                return Err(ExecArgumentError::new(
                    "args",
                    "must be an array of strings",
                ));
            }
        };

        let working_dir = match object.get("working_dir") {
            None => None,
            Some(Value::String(dir)) if dir.is_empty() => {
                return Err(ExecArgumentError::new("working_dir", "must not be empty"));
            }
            Some(Value::String(dir)) => Some(dir.clone()),
            Some(_) => {
                return Err(ExecArgumentError::new("working_dir", "must be a string"));
            }
        };

        let timeout_ms = match object.get("timeout_ms") {
            None => DEFAULT_EXEC_TIMEOUT_MS,
            Some(value) => match value.as_u64() {
                Some(timeout_ms) if timeout_ms >= 1 => timeout_ms,
                _ => {
                    return Err(ExecArgumentError::new(
                        "timeout_ms",
                        "must be a positive integer",
                    ));
                }
            },
        };

        Ok(Self {
            command,
            args,
            working_dir,
            timeout_ms,
        })
    }

    /// Returns the command followed by its arguments.
    pub fn argv(&self) -> Vec<String> {
        let mut argv = Vec::with_capacity(1 + self.args.len());
        argv.push(self.command.clone());
        argv.extend(self.args.iter().cloned());
        argv
    }
}

/// One `exec` argument that failed validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecArgumentError {
    /// Name of the rejected argument.
    pub argument: String,
    /// Rule the argument violated.
    pub detail: String,
}

impl ExecArgumentError {
    fn new(argument: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            argument: argument.into(),
            detail: detail.into(),
        }
    }

    /// Returns the error data carried by an `invalid_arguments` domain failure.
    pub fn data(&self) -> Value {
        serde_json::json!({
            "argument": self.argument,
            "detail": self.detail,
        })
    }
}

impl fmt::Display for ExecArgumentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid argument `{}`: {}", self.argument, self.detail)
    }
}

/// Result data of an `exec` call that ran to completion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecData {
    /// Process exit status.
    pub exit_code: i32,
    /// Bounded stdout tail.
    pub stdout: String,
    /// Bounded stderr tail.
    pub stderr: String,
}

impl ExecData {
    /// Builds result data with both streams cut to their trailing
    /// [`EXEC_TAIL_LIMIT`] bytes and marked when clipped.
    pub fn bounded(exit_code: i32, stdout: impl Into<String>, stderr: impl Into<String>) -> Self {
        Self {
            exit_code,
            stdout: bounded_tail(stdout.into()),
            stderr: bounded_tail(stderr.into()),
        }
    }
}

/// Cuts `text` to its final [`EXEC_TAIL_LIMIT`] bytes, keeping UTF-8 intact.
fn bounded_tail(text: String) -> String {
    if text.len() <= EXEC_TAIL_LIMIT {
        return text;
    }
    let mut start = text.len() - EXEC_TAIL_LIMIT;
    while start > 0 && !text.is_char_boundary(start) {
        start -= 1;
    }
    format!("[truncated {start} bytes]\n{}", &text[start..])
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        DEFAULT_EXEC_TIMEOUT_MS, EXEC_TAIL_LIMIT, ExecArgumentError, ExecData, ExecParams,
    };

    fn parse(value: serde_json::Value) -> Result<ExecParams, ExecArgumentError> {
        ExecParams::from_arguments(&value)
    }

    fn rejected(value: serde_json::Value, argument: &str, detail: &str) -> ExecArgumentError {
        let error = parse(value).expect_err("arguments must be rejected");
        assert_eq!(error.argument, argument);
        assert_eq!(error.detail, detail);
        error
    }

    // -----------------------------------------------------------------------
    // Argument validation.
    // -----------------------------------------------------------------------

    #[test]
    fn command_alone_gets_the_defaults() {
        let params = parse(json!({"command": "echo"})).expect("valid arguments");
        assert_eq!(
            params,
            ExecParams {
                command: "echo".to_owned(),
                args: Vec::new(),
                working_dir: None,
                timeout_ms: DEFAULT_EXEC_TIMEOUT_MS,
            }
        );
    }

    #[test]
    fn optional_arguments_are_carried_through() {
        let params = parse(json!({
            "command": "echo",
            "args": ["-n", "hello"],
            "working_dir": "/workspace",
            "timeout_ms": 5_000,
        }))
        .expect("valid arguments");
        assert_eq!(
            params,
            ExecParams {
                command: "echo".to_owned(),
                args: vec!["-n".to_owned(), "hello".to_owned()],
                working_dir: Some("/workspace".to_owned()),
                timeout_ms: 5_000,
            }
        );
    }

    #[test]
    fn argv_is_the_command_then_its_arguments() {
        let params = parse(json!({
            "command": "cargo",
            "args": ["test", "--all-targets"],
        }))
        .expect("valid arguments");
        assert_eq!(params.argv(), ["cargo", "test", "--all-targets"]);
    }

    #[test]
    fn non_object_arguments_are_rejected() {
        rejected(json!(["echo"]), "arguments", "must be an object");
    }

    #[test]
    fn unknown_argument_is_named() {
        rejected(
            json!({"command": "echo", "shell": true}),
            "shell",
            "unknown argument",
        );
    }

    #[test]
    fn unknown_arguments_are_reported_in_sorted_order() {
        rejected(
            json!({"command": "echo", "zebra": true, "alpha": true}),
            "alpha",
            "unknown argument",
        );
    }

    #[test]
    fn missing_command_is_required() {
        rejected(json!({}), "command", "is required");
    }

    #[test]
    fn non_string_command_is_rejected() {
        rejected(json!({"command": 7}), "command", "must be a string");
    }

    #[test]
    fn empty_command_is_rejected() {
        rejected(json!({"command": ""}), "command", "must not be empty");
    }

    #[test]
    fn argument_error_data_names_the_argument_and_detail() {
        let error = rejected(json!({"command": ""}), "command", "must not be empty");
        assert_eq!(
            error.data(),
            json!({"argument": "command", "detail": "must not be empty"})
        );
    }

    #[test]
    fn non_array_args_are_rejected() {
        rejected(
            json!({"command": "echo", "args": "-n"}),
            "args",
            "must be an array of strings",
        );
    }

    #[test]
    fn non_string_args_element_is_rejected() {
        rejected(
            json!({"command": "echo", "args": ["-n", 1]}),
            "args",
            "must be an array of strings",
        );
    }

    #[test]
    fn non_string_working_dir_is_rejected() {
        rejected(
            json!({"command": "echo", "working_dir": 5}),
            "working_dir",
            "must be a string",
        );
    }

    #[test]
    fn empty_working_dir_is_rejected() {
        rejected(
            json!({"command": "echo", "working_dir": ""}),
            "working_dir",
            "must not be empty",
        );
    }

    #[test]
    fn zero_timeout_is_rejected() {
        rejected(
            json!({"command": "echo", "timeout_ms": 0}),
            "timeout_ms",
            "must be a positive integer",
        );
    }

    #[test]
    fn non_integer_timeouts_are_rejected() {
        for timeout_ms in [json!(1.5), json!("1000"), json!(-1), json!(null)] {
            rejected(
                json!({"command": "echo", "timeout_ms": timeout_ms}),
                "timeout_ms",
                "must be a positive integer",
            );
        }
    }

    #[test]
    fn argument_error_display_names_the_argument_and_rule() {
        let error = rejected(json!({}), "command", "is required");
        assert_eq!(error.to_string(), "invalid argument `command`: is required");
    }

    // -----------------------------------------------------------------------
    // Bounded output.
    // -----------------------------------------------------------------------

    #[test]
    fn short_streams_are_unchanged() {
        let data = ExecData::bounded(1, "hello", "oops");
        assert_eq!(data.exit_code, 1);
        assert_eq!(data.stdout, "hello");
        assert_eq!(data.stderr, "oops");
    }

    #[test]
    fn stream_at_the_limit_is_unchanged() {
        let at_limit = "x".repeat(EXEC_TAIL_LIMIT);
        let data = ExecData::bounded(0, at_limit.clone(), at_limit.clone());
        assert_eq!(data.stdout, at_limit);
        assert_eq!(data.stderr, at_limit);
    }

    #[test]
    fn long_streams_keep_their_tail_and_mark_dropped_bytes() {
        let long = "x".repeat(EXEC_TAIL_LIMIT + 10);
        let tail = "x".repeat(EXEC_TAIL_LIMIT);
        let expected = format!("[truncated 10 bytes]\n{tail}");

        let data = ExecData::bounded(7, long.clone(), long);
        assert_eq!(data.exit_code, 7);
        assert_eq!(data.stdout, expected);
        assert_eq!(data.stderr, expected);
    }

    #[test]
    fn long_stream_clip_respects_utf8_character_boundaries() {
        // Three-byte `€` characters, 4200 bytes in total. The uncorrected cut
        // at byte 104 lands inside the character that starts at byte 102.
        let text = "€".repeat(1400);
        assert_eq!(text.len(), 4200);
        assert!(
            !text.is_char_boundary(text.len() - EXEC_TAIL_LIMIT),
            "test setup must split a character"
        );

        let data = ExecData::bounded(0, text.clone(), "");
        let marker = "[truncated 102 bytes]\n";
        assert_eq!(data.stdout, format!("{marker}{}", &text[102..]));

        let tail = &data.stdout[marker.len()..];
        assert!(tail.chars().all(|character| character == '€'));
        assert_eq!(tail.len(), 4098);
    }

    #[test]
    fn exec_data_serializes_with_stable_keys() {
        let data = ExecData::bounded(2, "out", "err");
        assert_eq!(
            serde_json::to_value(&data).expect("serialize"),
            json!({"exit_code": 2, "stdout": "out", "stderr": "err"})
        );
        assert_eq!(
            serde_json::from_value::<ExecData>(
                json!({"exit_code": 2, "stdout": "out", "stderr": "err"})
            )
            .expect("deserialize"),
            data
        );
    }
}
