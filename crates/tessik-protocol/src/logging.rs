//! Tracing setup shared by every Tessik binary.

use tracing_subscriber::EnvFilter;

/// Environment variable that sets the tracing filter.
pub const LOG_FILTER_ENV: &str = "TESSIK_LOG";

/// Initializes the global tracing subscriber from [`LOG_FILTER_ENV`]
/// (default `"info"`).
///
/// Invalid filters warn on stderr and fall back to `"info"`. A second call is
/// a no-op, never a panic.
pub fn init_logging() {
    let filter = match std::env::var(LOG_FILTER_ENV) {
        Ok(value) if !value.is_empty() => match EnvFilter::try_new(&value) {
            Ok(filter) => filter,
            Err(error) => {
                eprintln!(
                    "warning: invalid {LOG_FILTER_ENV} filter `{value}`: {error}; falling back to `info`"
                );
                EnvFilter::new("info")
            }
        },
        _ => EnvFilter::new("info"),
    };

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_target(false)
        .try_init();
}
