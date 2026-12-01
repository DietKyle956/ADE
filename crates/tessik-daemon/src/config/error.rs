//! The single error type shared by configuration loading and validation.

use std::fmt;

use serde_json::json;

/// A configuration failure, located at one field path.
///
/// The path is dot-separated and names the offending key (for example
/// `services.app.ports`); the detail is operator-facing prose describing the
/// rule that failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    field: String,
    detail: String,
}

impl ConfigError {
    /// Creates an error located at `field` with an operator-facing `detail`.
    pub fn new(field: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            detail: detail.into(),
        }
    }

    /// Returns the field path the failure belongs to.
    pub fn field(&self) -> &str {
        &self.field
    }

    /// Returns the detail describing the failed rule.
    pub fn detail(&self) -> &str {
        &self.detail
    }

    /// Renders the error as the JSON object emitted on the wire.
    pub fn data(&self) -> serde_json::Value {
        json!({"field": self.field, "detail": self.detail})
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid workspace config at `{}`: {}",
            self.field, self.detail
        )
    }
}

impl std::error::Error for ConfigError {}
