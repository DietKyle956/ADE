//! The tool catalog exposed to MCP clients.

use std::sync::LazyLock;

use serde_json::{Value, json};

/// One tool the daemon can execute on behalf of a client.
#[derive(Debug, Clone)]
pub struct ToolDefinition {
    pub name: &'static str,
    pub description: &'static str,
    /// A JSON Schema object describing the tool input.
    pub input_schema: Value,
}

/// Number of entries returned by [`tools`].
pub const TOOL_COUNT: usize = 13;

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
            description: "Create a new browser session and return its identifier.",
            input_schema: schema(
                json!({ "name": { "type": "string", "description": "Optional session label." } }),
                &[],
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
            description: "Click the element matching a selector.",
            input_schema: schema(json!({ "selector": { "type": "string" } }), &["selector"]),
        },
        ToolDefinition {
            name: "type",
            description: "Type text into the element matching a selector.",
            input_schema: schema(
                json!({
                    "selector": { "type": "string" },
                    "text": { "type": "string" },
                }),
                &["selector", "text"],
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
            description: "Wait for a duration or for a selector to appear.",
            input_schema: schema(
                json!({
                    "ms": { "type": "integer", "minimum": 0 },
                    "selector": { "type": "string" },
                }),
                &[],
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
            description: "Record a progress or status report for the session.",
            input_schema: schema(json!({ "message": { "type": "string" } }), &["message"]),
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
                    "command": { "type": "string" },
                    "args": { "type": "array", "items": { "type": "string" } },
                }),
                &["command"],
            ),
        },
        ToolDefinition {
            name: "service_restart",
            description: "Restart a named session service.",
            input_schema: schema(json!({ "service": { "type": "string" } }), &["service"]),
        },
    ]
});

/// The full tool catalog, in stable order.
pub fn tools() -> &'static [ToolDefinition] {
    &*TOOLS
}
