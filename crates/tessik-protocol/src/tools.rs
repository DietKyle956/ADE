//! The tool catalog exposed to MCP clients.

use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// One tool the daemon can execute on behalf of a client.
#[derive(Debug, Clone, Serialize)]
pub struct ToolDefinition {
    pub name: &'static str,
    pub description: &'static str,
    /// A JSON Schema object describing the tool input.
    pub input_schema: Value,
}

/// Number of entries returned by [`tools`].
pub const TOOL_COUNT: usize = 13;

/// Stable name of the Tool that opens a Session.
pub const SESSION_CREATE_TOOL: &str = "session_create";

impl ToolDefinition {
    /// Whether this Tool needs an existing Session to run.
    ///
    /// Every Tool except [`SESSION_CREATE_TOOL`] operates on a Session that the
    /// client already opened, so it requires a `session_id` in its params.
    pub fn requires_session(&self) -> bool {
        self.name != SESSION_CREATE_TOOL
    }
}

/// The catalog entry with this stable name, if one exists.
pub fn find(name: &str) -> Option<&'static ToolDefinition> {
    TOOLS.iter().find(|tool| tool.name == name)
}

/// The envelope shared by every Tool call.
///
/// `name` selects the catalog entry, `arguments` carries the tool-specific
/// input object, and `session_id` is present whenever the Tool needs an
/// existing Session. Unknown fields are tolerated so additive params stay
/// minor-version compatible.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallParams {
    /// Stable Tool name, e.g. `navigate`.
    pub name: String,
    /// Tool-specific input object.
    pub arguments: Value,
    /// Session the call targets; absent only for `session_create`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<crate::session::SessionId>,
}

impl ToolCallParams {
    /// Decodes and validates the envelope shared by every Tool call.
    ///
    /// # Errors
    ///
    /// Returns a message naming `name`, `arguments`, and an optional UUID
    /// `session_id` when decoding fails, or when `arguments` is not a JSON
    /// object.
    pub fn from_value(params: Value) -> Result<Self, String> {
        let decoded: Self = serde_json::from_value(params).map_err(|error| {
            format!(
                "tool call params must be an object with a string `name`, an object `arguments`, \
                 and an optional UUID `session_id`: {error}"
            )
        })?;
        if !decoded.arguments.is_object() {
            return Err(format!(
                "tool call `{}` has non-object `arguments`; expected a JSON object",
                decoded.name
            ));
        }
        Ok(decoded)
    }
}

fn schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

static TOOLS: LazyLock<[ToolDefinition; TOOL_COUNT]> = LazyLock::new(|| {
    [
        ToolDefinition {
            name: "session_create",
            description: "Provision an Environment for a Workspace and return the ready Session.",
            input_schema: schema(
                json!({
                    "workspace": { "type": "string", "description": "Absolute Workspace path." },
                    "name": { "type": "string", "description": "Optional session label." },
                }),
                &["workspace"],
            ),
        },
        ToolDefinition {
            name: "session_end",
            description: "End a session and release its resources.",
            input_schema: schema(
                json!({ "session_id": { "type": "string", "format": "uuid" } }),
                &["session_id"],
            ),
        },
        ToolDefinition {
            name: "session_get",
            description: "Read the current state of a session.",
            input_schema: schema(
                json!({ "session_id": { "type": "string", "format": "uuid" } }),
                &["session_id"],
            ),
        },
        ToolDefinition {
            name: "navigate",
            description: "Navigate the session to a URL.",
            input_schema: schema(
                json!({ "url": { "type": "string", "format": "uri" } }),
                &["url"],
            ),
        },
        ToolDefinition {
            name: "click",
            description: "Click the element identified by a stable accessibility ref from a snapshot.",
            input_schema: schema(
                json!({ "ref": { "type": "string", "description": "Stable accessibility ref from a snapshot." } }),
                &["ref"],
            ),
        },
        ToolDefinition {
            name: "type",
            description: "Type text into the element identified by a stable accessibility ref from a snapshot.",
            input_schema: schema(
                json!({
                    "ref": { "type": "string", "description": "Stable accessibility ref from a snapshot." },
                    "text": { "type": "string", "description": "Text to type." },
                }),
                &["ref", "text"],
            ),
        },
        ToolDefinition {
            name: "press",
            description: "Press a single key or key combination.",
            input_schema: schema(
                json!({ "key": { "type": "string", "description": "Key name, e.g. Enter." } }),
                &["key"],
            ),
        },
        ToolDefinition {
            name: "wait",
            description: "Wait until the element with a stable accessibility ref reaches the expected state.",
            input_schema: schema(
                json!({
                    "ref": { "type": "string", "description": "Stable accessibility ref from a snapshot." },
                    "state": { "type": "string", "description": "Expected state, e.g. visible." },
                }),
                &["ref", "state"],
            ),
        },
        ToolDefinition {
            name: "snapshot",
            description: "Capture a snapshot of the current page state.",
            input_schema: schema(
                json!({ "name": { "type": "string", "description": "Optional snapshot label." } }),
                &[],
            ),
        },
        ToolDefinition {
            name: "report",
            description: "Return the accumulated Evidence Bundle and create a Checkpoint.",
            input_schema: schema(json!({}), &[]),
        },
        ToolDefinition {
            name: "artifact_get",
            description: "Fetch an artifact by identifier.",
            input_schema: schema(json!({ "id": { "type": "string" } }), &["id"]),
        },
        ToolDefinition {
            name: "exec",
            description: "Run a command in the session environment.",
            input_schema: schema(
                json!({
                    "command": { "type": "string", "minLength": 1 },
                    "args": { "type": "array", "items": { "type": "string" } },
                    "working_dir": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Working directory; defaults to the workspace setup working directory.",
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Command deadline in milliseconds.",
                    },
                }),
                &["command"],
            ),
        },
        ToolDefinition {
            name: "service_restart",
            description: "Restart a named session service.",
            input_schema: schema(
                json!({ "service": { "type": "string", "minLength": 1 } }),
                &["service"],
            ),
        },
    ]
});

/// The full tool catalog, in stable order.
pub fn tools() -> &'static [ToolDefinition] {
    &*TOOLS
}
