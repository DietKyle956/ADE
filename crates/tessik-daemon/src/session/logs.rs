//! Session log capture and bounded log tails.
//!
//! Captured logs are persisted under `<data_dir>/sessions/<id>/logs/`, capped
//! at [`LOG_FILE_LIMIT`] bytes with an explicit truncation marker. Session
//! results carry only the final [`LOG_TAIL_LIMIT`] bytes of a captured log,
//! with the same marker. Both cuts respect UTF-8 character boundaries, so a
//! clipped value is always valid UTF-8.

use std::fs;
use std::io;
use std::path::Path;

use tessik_protocol::LOG_TAIL_LIMIT;

use crate::runtime::Runtime;

/// Largest persisted log file, in bytes.
pub(crate) const LOG_FILE_LIMIT: usize = 256 * 1024;

/// Appends a setup command's stdout followed by its stderr to a Service log.
pub(crate) fn append_setup(dir: &Path, service: &str, stdout: &str, stderr: &str) {
    let mut text = String::with_capacity(stdout.len() + stderr.len());
    text.push_str(stdout);
    text.push_str(stderr);
    let _ = store(dir, service, &text);
}

/// Fetches a container's logs, persists what is new, and returns the log.
///
/// Container logs are cumulative across restarts, so `seen` carries how many
/// bytes of the previous fetch were already persisted. Only the suffix beyond
/// that offset is appended; without it a restarted Service would persist its
/// whole log again on every capture. `seen` advances only after a successful
/// fetch. The returned text is the persisted log, not just the runtime output:
/// setup output appended earlier to the app Service's log is part of what the
/// Service reports. A failed fetch still returns whatever was already
/// persisted, so a silent app with setup output does not report an empty tail.
pub(crate) async fn capture(
    runtime: &Runtime,
    container: &str,
    dir: &Path,
    service: &str,
    seen: &mut usize,
) -> String {
    let Ok(runtime_log) = runtime.logs(container).await else {
        return store(dir, service, "").unwrap_or_default();
    };
    let mut offset = (*seen).min(runtime_log.len());
    while offset > 0 && !runtime_log.is_char_boundary(offset) {
        offset -= 1;
    }
    match store(dir, service, &runtime_log[offset..]) {
        Ok(stored) => {
            // Advance only after the new suffix is durable, so a failed write
            // is retried by the next capture instead of being dropped.
            *seen = runtime_log.len();
            stored
        }
        Err(_) => runtime_log,
    }
}

/// Returns the final [`LOG_TAIL_LIMIT`] bytes of `text`, marked when clipped.
pub(crate) fn tail(text: &str) -> String {
    clip(text, LOG_TAIL_LIMIT)
}

/// Appends `text` to a Service's log file and returns the persisted contents.
///
/// The file keeps the newest [`LOG_FILE_LIMIT`] bytes; the returned value is
/// exactly what was written, so callers report the same log they persisted.
fn store(dir: &Path, service: &str, text: &str) -> io::Result<String> {
    fs::create_dir_all(dir)?;
    let path = dir.join(format!("{}.log", file_name(service)));
    let mut combined = match fs::read_to_string(&path) {
        Ok(existing) => existing,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    combined.push_str(text);
    let clipped = clip(&combined, LOG_FILE_LIMIT);
    fs::write(&path, &clipped)?;
    Ok(clipped)
}

/// Cuts `text` to its final `limit` bytes, keeping UTF-8 intact.
fn clip(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let start = floor_char_boundary(text, text.len() - limit);
    format!("[truncated {} bytes]\n{}", start, &text[start..])
}

/// Returns the largest character boundary at or below `index`.
fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// Turns a Service name into a single safe log file stem.
///
/// Service log names keep case and dots for operator readability, unlike the
/// engine-safe lowercase volume slugs built in `provision`; the two never need
/// to agree.
fn file_name(service: &str) -> String {
    let name: String = service
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '.') {
                character
            } else {
                '-'
            }
        })
        .collect();
    let name = name.trim_matches(['-', '.']);
    if name.is_empty() {
        "service".to_owned()
    } else {
        name.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;
    use tessik_protocol::LOG_TAIL_LIMIT;

    use super::{append_setup, clip, store, tail};

    #[test]
    fn captured_log_includes_earlier_setup_output() {
        let dir = TempDir::new().expect("temp dir");
        append_setup(dir.path(), "web", "tessik-setup-ran\n", "setup-warning\n");

        let captured = store(dir.path(), "web", "runtime line\n").expect("capture");

        assert!(captured.contains("tessik-setup-ran"));
        assert!(captured.contains("setup-warning"));
        assert!(captured.ends_with("runtime line\n"));
        assert_eq!(tail(&captured), captured);
    }

    #[test]
    fn short_text_is_returned_verbatim() {
        assert_eq!(tail("short"), "short");
    }

    #[test]
    fn tail_keeps_the_newest_bytes_and_marks_the_clip() {
        let text = "x".repeat(LOG_TAIL_LIMIT + 10);
        let clipped = tail(&text);
        assert!(clipped.starts_with("[truncated 10 bytes]\n"));
        assert_eq!(
            clipped.len(),
            "[truncated 10 bytes]\n".len() + LOG_TAIL_LIMIT
        );
    }

    #[test]
    fn clip_respects_utf8_character_boundaries() {
        // Bytes: a(1) b(1) then three two-byte characters.
        let text = "ab\u{e9}\u{e9}\u{e9}";
        let clipped = clip(text, 5);
        assert_eq!(clipped, "[truncated 2 bytes]\n\u{e9}\u{e9}\u{e9}");
    }
}
