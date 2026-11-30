//! Tessik MCP server library (walking skeleton).
//!
//! This build has no MCP stdio server yet. [`run`] recognizes `--version` and
//! reports every other invocation as unsupported, returning the process exit
//! code instead of terminating so the behavior stays testable.

/// Diagnostic printed for every invocation that is not `--version`.
const UNSUPPORTED: &str =
    "tessik-mcp: the MCP stdio server is not implemented in this build; only --version is supported";

/// Runs the CLI with the given arguments (excluding the program name).
///
/// Returns the process exit code: `0` after printing the package version for
/// `--version`, otherwise `2` after printing [`UNSUPPORTED`] to stderr.
pub fn run(args: &[String]) -> u8 {
    match args {
        [flag] if flag == "--version" => {
            println!("tessik-mcp {}", env!("CARGO_PKG_VERSION"));
            0
        }
        _ => {
            eprintln!("{UNSUPPORTED}");
            2
        }
    }
}
