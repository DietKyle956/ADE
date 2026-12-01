//! The single error type shared by configuration loading and validation.

use std::fmt;

use serde_json::json;

/// A configuration failure, located at one field path.
///
/// The path joins its segments with dots and addresses repeated entries by
/// zero-based index in brackets (for example `services[0].ports`, or
/// `setup.cache_dirs[1]`); the detail is operator-facing prose describing the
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

#[cfg(test)]
mod tests {
    use super::ConfigError;

    #[test]
    fn data_and_display_expose_the_indexed_field_and_detail() {
        let error = ConfigError::new("services[0].ports", "service must declare a port");
        assert_eq!(
            error.data(),
            serde_json::json!({
                "field": "services[0].ports",
                "detail": "service must declare a port",
            })
        );
        assert_eq!(
            error.to_string(),
            "invalid workspace config at `services[0].ports`: service must declare a port"
        );
    }
}
