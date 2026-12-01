//! The MCP tool catalog.
//!
//! Expected names and counts are written literally from the product spec, not
//! recomputed with the code under test. A catalog that loses a tool, renames
//! one, or ships an entry with an empty description or a non-object schema
//! fails here.

use std::collections::HashSet;

use tessik_protocol::tools::{TOOL_COUNT, tools};

// ---------------------------------------------------------------------------
// Catalog shape.
// ---------------------------------------------------------------------------

#[test]
fn catalog_has_exactly_thirteen_tools() {
    // The brief names thirteen tools; the constant and the array must each
    // match the spec's number independently.
    assert_eq!(TOOL_COUNT, 13);
    assert_eq!(tools().len(), 13);
}

#[test]
fn catalog_names_are_the_literal_stable_thirteen() {
    let expected = [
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

    let actual: Vec<&str> = tools().iter().map(|tool| tool.name).collect();
    assert_eq!(actual, expected);

    // A duplicate name would make MCP and SDK catalogs ambiguous.
    let mut seen: HashSet<&str> = HashSet::new();
    let duplicates: Vec<&str> = actual
        .iter()
        .copied()
        .filter(|name| !seen.insert(name))
        .collect();
    assert!(
        duplicates.is_empty(),
        "duplicate tool names in the catalog: {duplicates:?}"
    );
}

// ---------------------------------------------------------------------------
// Entry descriptions and input schemas.
// ---------------------------------------------------------------------------

#[test]
fn catalog_entries_describe_their_input() {
    for tool in tools() {
        assert!(
            !tool.description.trim().is_empty(),
            "tool `{}` has an empty description",
            tool.name
        );

        let schema = tool
            .input_schema
            .as_object()
            .unwrap_or_else(|| panic!("tool `{}` input_schema is not an object", tool.name));

        assert_eq!(
            schema.get("type").and_then(|value| value.as_str()),
            Some("object"),
            "tool `{}` input_schema type is not \"object\"",
            tool.name
        );

        assert!(
            schema
                .get("properties")
                .and_then(|value| value.as_object())
                .is_some(),
            "tool `{}` input_schema properties is not an object",
            tool.name
        );

        assert!(
            schema
                .get("required")
                .and_then(|value| value.as_array())
                .is_some(),
            "tool `{}` input_schema required is not an array",
            tool.name
        );
    }
}
