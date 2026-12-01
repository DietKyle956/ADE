//! The `service_restart` Tool contract: argument validation.
//!
//! `service_restart` restarts one named Service in a Session and waits for it
//! to become ready. Its input is validated here, before the daemon touches a
//! runtime, so every surface rejects the same malformed calls with the same
//! [`ServiceRestartArgumentError`].

use std::fmt;

use serde_json::Value;

/// Argument names accepted by `service_restart`.
const KNOWN_ARGUMENTS: [&str; 1] = ["service"];

/// Arguments of the `service_restart` Tool, validated from the raw JSON object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceRestartParams {
    /// Name of the Service to restart.
    pub service: String,
}

impl ServiceRestartParams {
    /// Decodes and validates the `arguments` object of a `service_restart`
    /// call.
    ///
    /// # Errors
    ///
    /// Returns the first invalid argument: unknown keys, then `service`, in
    /// that order.
    pub fn from_arguments(value: &Value) -> Result<Self, ServiceRestartArgumentError> {
        let object = value
            .as_object()
            .ok_or_else(|| ServiceRestartArgumentError::new("arguments", "must be an object"))?;

        let unknown = object
            .keys()
            .map(String::as_str)
            .filter(|name| !KNOWN_ARGUMENTS.contains(name))
            .min();
        if let Some(unknown) = unknown {
            return Err(ServiceRestartArgumentError::new(
                unknown,
                "unknown argument",
            ));
        }

        let service = match object.get("service") {
            None => return Err(ServiceRestartArgumentError::new("service", "is required")),
            Some(Value::String(service)) if service.is_empty() => {
                return Err(ServiceRestartArgumentError::new(
                    "service",
                    "must not be empty",
                ));
            }
            Some(Value::String(service)) => service.clone(),
            Some(_) => {
                return Err(ServiceRestartArgumentError::new(
                    "service",
                    "must be a string",
                ));
            }
        };

        Ok(Self { service })
    }
}

/// One `service_restart` argument that failed validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceRestartArgumentError {
    /// Name of the rejected argument.
    pub argument: String,
    /// Rule the argument violated.
    pub detail: String,
}

impl ServiceRestartArgumentError {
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

impl fmt::Display for ServiceRestartArgumentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid argument `{}`: {}", self.argument, self.detail)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{ServiceRestartArgumentError, ServiceRestartParams};

    fn parse(
        value: serde_json::Value,
    ) -> Result<ServiceRestartParams, ServiceRestartArgumentError> {
        ServiceRestartParams::from_arguments(&value)
    }

    fn rejected(
        value: serde_json::Value,
        argument: &str,
        detail: &str,
    ) -> ServiceRestartArgumentError {
        let error = parse(value).expect_err("arguments must be rejected");
        assert_eq!(error.argument, argument);
        assert_eq!(error.detail, detail);
        error
    }

    #[test]
    fn service_alone_is_accepted() {
        let params = parse(json!({"service": "db"})).expect("valid arguments");
        assert_eq!(
            params,
            ServiceRestartParams {
                service: "db".to_owned(),
            }
        );
    }

    #[test]
    fn non_object_arguments_are_rejected() {
        rejected(json!(["db"]), "arguments", "must be an object");
    }

    #[test]
    fn unknown_argument_is_named() {
        rejected(
            json!({"service": "db", "extra": 1}),
            "extra",
            "unknown argument",
        );
    }

    #[test]
    fn unknown_arguments_are_reported_in_sorted_order() {
        rejected(
            json!({"service": "db", "zebra": true, "alpha": true}),
            "alpha",
            "unknown argument",
        );
    }

    #[test]
    fn missing_service_is_required() {
        rejected(json!({}), "service", "is required");
    }

    #[test]
    fn non_string_service_is_rejected() {
        rejected(json!({"service": 7}), "service", "must be a string");
    }

    #[test]
    fn empty_service_is_rejected() {
        rejected(json!({"service": ""}), "service", "must not be empty");
    }

    #[test]
    fn argument_error_data_names_the_argument_and_detail() {
        let error = rejected(json!({"service": ""}), "service", "must not be empty");
        assert_eq!(
            error.data(),
            json!({"argument": "service", "detail": "must not be empty"})
        );
    }

    #[test]
    fn argument_error_display_names_the_argument_and_rule() {
        let error = rejected(json!({}), "service", "is required");
        assert_eq!(error.to_string(), "invalid argument `service`: is required");
    }
}
