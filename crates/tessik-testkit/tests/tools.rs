//! Black-box tests for the tool-routing contract.
//!
//! Each test spawns the real `tessikd` binary, negotiates the contract with
//! the typed client over a real Unix socket, and drives `tools.list` and
//! `tools.call` with literal params. They prove the catalog shape, the
//! validation order that decides between protocol and domain failures, and
//! that every enumerated method is routed after negotiation.

use std::collections::HashSet;

use serde_json::{Value, json};
use tessik_protocol::method::{ALL_METHODS, Method};
use tessik_protocol::{Client, ErrorCode, Outcome, ToolError};
use tessik_testkit::TestDaemon;

/// A literal session UUID that no daemon session can own.
const UNKNOWN_SESSION: &str = "2f5b7d9e-1c3a-4c5e-8f00-123456789abc";

/// The exact catalog `tools.list` serves, in order.
const CATALOG: [&str; 13] = [
    "session_create",
    "session_end",
    "session_get",
    "navigate",
    "click",
    "type",
    "press",
    "wait",
    "snapshot",
    "report",
    "artifact_get",
    "exec",
    "service_restart",
];

/// Spawns a daemon and returns it with a negotiated client.
async fn spawn_with_client() -> (TestDaemon, Client) {
    let daemon = TestDaemon::spawn().await.expect("daemon should spawn");
    let client = daemon.connect().await.expect("client should connect");
    (daemon, client)
}

/// Asserts an outcome is the error envelope carrying `expected_code` and
/// returns the decoded tool error.
fn assert_error_envelope<'a>(outcome: &'a Outcome<Value>, expected_code: &str) -> &'a ToolError {
    assert!(
        outcome.is_error(),
        "expected the {expected_code} error envelope, got {outcome:?}"
    );
    match outcome {
        Outcome::Error { error } => {
            assert_eq!(
                error.code, expected_code,
                "unexpected envelope code: {error:?}"
            );
            assert!(
                !error.message.is_empty(),
                "the error envelope should explain itself: {error:?}"
            );
            error
        }
        other => panic!("expected the error envelope, got {other:?}"),
    }
}

/// Asserts an outcome is the successful envelope and returns its data.
fn assert_ok(outcome: &Outcome<Value>) -> &Value {
    match outcome {
        Outcome::Ok { data } => data,
        other => panic!("expected the ok envelope, got {other:?}"),
    }
}

/// Asserts a `tools.call` request failed on the protocol channel with
/// `invalid_params`.
async fn assert_invalid_params(client: &Client, params: Value) {
    let error = client
        .request::<Value>(Method::ToolsCall, params.clone())
        .await
        .expect_err("params that do not match the method should fail on the protocol channel");
    assert_eq!(
        error.code,
        ErrorCode::InvalidParams,
        "unexpected protocol failure for {params}: {error:?}"
    );
}

#[tokio::test]
async fn tools_list_returns_the_thirteen_tool_catalog_without_a_session() {
    let (daemon, client) = spawn_with_client().await;

    let outcome = client
        .request::<Value>(Method::ToolsList, json!({}))
        .await
        .expect("tools.list should answer with an envelope, not a protocol error");
    let data = assert_ok(&outcome);

    let tools = data
        .get("tools")
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("tools.list should serve a tools array: {data:?}"));
    assert_eq!(
        tools.len(),
        CATALOG.len(),
        "tools.list should serve the full catalog: {tools:?}"
    );

    let names: Vec<&str> = tools
        .iter()
        .map(|tool| {
            tool.get("name")
                .and_then(Value::as_str)
                .unwrap_or_else(|| panic!("every tool should carry a name: {tool:?}"))
        })
        .collect();
    assert_eq!(names, CATALOG, "tools.list should keep catalog order");

    let unique: HashSet<&str> = names.iter().copied().collect();
    assert_eq!(unique.len(), names.len(), "tool names should be unique");

    for tool in tools {
        let name = tool["name"].as_str().unwrap_or("unnamed tool");
        let description = tool
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("tool {name} should carry a string description"));
        assert!(
            !description.is_empty(),
            "tool {name} should describe itself"
        );

        let schema = tool
            .get("input_schema")
            .and_then(Value::as_object)
            .unwrap_or_else(|| panic!("tool {name} should carry an object input_schema"));
        assert_eq!(
            schema.get("type").and_then(Value::as_str),
            Some("object"),
            "tool {name} should declare an object input schema"
        );
    }

    client.close().await;
    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn tools_list_keeps_the_connection_serving() {
    let (daemon, client) = spawn_with_client().await;

    let outcome = client
        .request::<Value>(Method::ToolsList, json!({}))
        .await
        .expect("tools.list should answer with an envelope");
    assert_ok(&outcome);

    let contract = client
        .contract_version()
        .await
        .expect("the same connection should still serve contract.version");
    assert_eq!(contract.protocol_major, 1);

    client.close().await;
    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn unknown_tool_returns_unknown_tool_envelope_without_a_session() {
    let (daemon, client) = spawn_with_client().await;

    let outcome = client
        .request::<Value>(
            Method::ToolsCall,
            json!({"name": "not_a_tool", "arguments": {}}),
        )
        .await
        .expect("a well-formed tools.call should answer with an envelope");
    let error = assert_error_envelope(&outcome, "unknown_tool");

    let data = error
        .data
        .as_ref()
        .unwrap_or_else(|| panic!("unknown_tool should carry detail: {error:?}"));
    assert_eq!(
        data.get("tool").and_then(Value::as_str),
        Some("not_a_tool"),
        "unknown_tool should name the requested tool: {data:?}"
    );

    let list = client
        .request::<Value>(Method::ToolsList, json!({}))
        .await
        .expect("the same connection should still serve tools.list");
    assert_ok(&list);

    client.close().await;
    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn unknown_tool_wins_over_an_unknown_session() {
    let (daemon, client) = spawn_with_client().await;

    let outcome = client
        .request::<Value>(
            Method::ToolsCall,
            json!({
                "name": "not_a_tool",
                "arguments": {},
                "session_id": UNKNOWN_SESSION,
            }),
        )
        .await
        .expect("a well-formed tools.call should answer with an envelope");
    assert_error_envelope(&outcome, "unknown_tool");

    client.close().await;
    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn known_tool_with_unknown_session_returns_unknown_session() {
    let (daemon, client) = spawn_with_client().await;

    let outcome = client
        .request::<Value>(
            Method::ToolsCall,
            json!({
                "name": "navigate",
                "arguments": {"url": "https://example.test"},
                "session_id": UNKNOWN_SESSION,
            }),
        )
        .await
        .expect("a well-formed tools.call should answer with an envelope");
    let error = assert_error_envelope(&outcome, "unknown_session");

    let data = error
        .data
        .as_ref()
        .unwrap_or_else(|| panic!("unknown_session should carry detail: {error:?}"));
    assert_eq!(
        data.get("session_id").and_then(Value::as_str),
        Some(UNKNOWN_SESSION),
        "unknown_session should echo the requested session: {data:?}"
    );

    client.close().await;
    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn known_session_tool_requires_a_uuid_session_id() {
    let (daemon, client) = spawn_with_client().await;

    assert_invalid_params(
        &client,
        json!({"name": "navigate", "arguments": {"url": "https://example.test"}}),
    )
    .await;
    assert_invalid_params(
        &client,
        json!({
            "name": "navigate",
            "arguments": {"url": "https://example.test"},
            "session_id": "not-a-uuid",
        }),
    )
    .await;

    client.close().await;
    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn session_create_without_workspace_is_invalid_params() {
    let (daemon, client) = spawn_with_client().await;

    assert_invalid_params(&client, json!({"name": "session_create", "arguments": {}})).await;

    client.close().await;
    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn session_create_with_relative_workspace_returns_invalid_config() {
    let (daemon, client) = spawn_with_client().await;

    let outcome = client
        .request::<Value>(
            Method::ToolsCall,
            json!({"name": "session_create", "arguments": {"workspace": "relative/ws"}}),
        )
        .await
        .expect("a well-formed tools.call should answer with an envelope");
    let error = assert_error_envelope(&outcome, "invalid_config");
    let data = error
        .data
        .as_ref()
        .unwrap_or_else(|| panic!("invalid_config should carry detail: {error:?}"));
    assert_eq!(
        data.get("field").and_then(Value::as_str),
        Some("workspace"),
        "a relative workspace should be located at workspace: {data:?}"
    );
    assert!(
        data.get("detail")
            .and_then(Value::as_str)
            .is_some_and(|detail| !detail.is_empty()),
        "invalid_config should explain itself: {data:?}"
    );

    client.close().await;
    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn session_create_rejects_a_session_id() {
    let (daemon, client) = spawn_with_client().await;

    assert_invalid_params(
        &client,
        json!({
            "name": "session_create",
            "arguments": {},
            "session_id": UNKNOWN_SESSION,
        }),
    )
    .await;

    client.close().await;
    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn tools_call_rejects_malformed_params() {
    let (daemon, client) = spawn_with_client().await;

    let malformed = [
        json!({}),
        json!({"name": "navigate"}),
        json!({"name": "navigate", "arguments": []}),
        json!({"name": 7, "arguments": {}}),
        json!({"name": "not_a_tool", "arguments": []}),
    ];
    for params in malformed {
        assert_invalid_params(&client, params).await;
    }

    client.close().await;
    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}

#[tokio::test]
async fn every_contract_method_is_routed() {
    let (daemon, client) = spawn_with_client().await;

    for method in ALL_METHODS {
        match method {
            Method::ContractVersion => {
                let outcome = client
                    .request::<Value>(method, json!({"client_protocol_major": 1}))
                    .await
                    .expect("contract.version should answer with an envelope");
                assert!(
                    matches!(outcome, Outcome::Ok { .. }),
                    "contract.version should stay ok after negotiation: {outcome:?}"
                );
            }
            Method::ToolsList => {
                let outcome = client
                    .request::<Value>(method, json!({}))
                    .await
                    .expect("tools.list should answer with an envelope");
                assert!(
                    matches!(outcome, Outcome::Ok { .. }),
                    "tools.list should stay ok: {outcome:?}"
                );
            }
            Method::ToolsCall => {
                let error = client
                    .request::<Value>(method, json!({}))
                    .await
                    .expect_err("tools.call with empty params should fail on the protocol channel");
                assert_eq!(
                    error.code,
                    ErrorCode::InvalidParams,
                    "tools.call with empty params should be invalid params: {error:?}"
                );
            }
            Method::SessionCreate | Method::SessionEnd => {
                let error = client
                    .request::<Value>(method, json!({}))
                    .await
                    .expect_err(
                        "session lifecycle methods with empty params should fail on the protocol channel",
                    );
                assert_eq!(
                    error.code,
                    ErrorCode::InvalidParams,
                    "{method} with empty params should be invalid params: {error:?}"
                );
            }
            other => {
                let outcome = client
                    .request::<Value>(other, json!({}))
                    .await
                    .expect("every method should answer with an envelope");
                assert_error_envelope(&outcome, "not_implemented");
            }
        }
    }

    client.close().await;
    daemon
        .shutdown()
        .await
        .expect("daemon should shut down cleanly");
}
