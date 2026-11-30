//! Newline-delimited JSON framing over any async byte stream.

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

/// Largest frame accepted on either side, measured on the raw line including
/// its trailing newline delimiter.
pub const MAX_FRAME_SIZE: usize = 1024 * 1024;

/// Framing failures.
#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("frame exceeds the 1 MiB limit")]
    TooLarge {
        /// Request id recovered from the first [`MAX_FRAME_SIZE`] bytes when one
        /// is present there, so a caller can still answer the oversized request.
        recovered_id: Option<u64>,
    },
    #[error("frame I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("frame JSON failed: {0}")]
    Json(#[from] serde_json::Error),
}

/// Serializes `value` as one JSON line and flushes it.
pub async fn write_frame<W, T>(writer: &mut W, value: &T) -> Result<(), FrameError>
where
    W: AsyncWrite + Unpin,
    T: serde::Serialize + ?Sized,
{
    let mut frame = serde_json::to_vec(value)?;
    frame.push(b'\n');
    writer.write_all(&frame).await?;
    writer.flush().await?;
    Ok(())
}

/// Reads one JSON line, returning `None` at a clean EOF.
///
/// The [`MAX_FRAME_SIZE`] cap applies to the raw line as read from the
/// stream, including its trailing newline delimiter, and is checked before
/// the delimiter is stripped. Reading never buffers more than
/// [`MAX_FRAME_SIZE`] bytes: an oversized line yields [`FrameError::TooLarge`]
/// carrying any request id recoverable from those bytes, and the rest of the
/// line is then discarded.
pub async fn read_frame<R>(reader: &mut R) -> Result<Option<Vec<u8>>, FrameError>
where
    R: AsyncBufRead + Unpin,
{
    let mut frame = Vec::new();
    loop {
        let buffer = reader.fill_buf().await?;
        if buffer.is_empty() {
            if frame.is_empty() {
                return Ok(None);
            }
            // A final frame may end at EOF without a newline delimiter.
            break;
        }

        let newline = buffer.iter().position(|&byte| byte == b'\n');
        let take = newline.map_or(buffer.len(), |index| index + 1);

        if frame.len() + take > MAX_FRAME_SIZE {
            // Keep exactly the bytes inside the limit so an id can still be
            // recovered. The delimiter lies beyond them, so the remainder of
            // the line is still unread and must be discarded before the caller
            // writes a response, otherwise a reset could swallow it.
            let room = MAX_FRAME_SIZE - frame.len();
            frame.extend_from_slice(&buffer[..room]);
            reader.consume(room);
            let recovered_id = recover_id(&frame);
            drain_line(reader).await?;
            return Err(FrameError::TooLarge { recovered_id });
        }

        frame.extend_from_slice(&buffer[..take]);
        reader.consume(take);
        if newline.is_some() {
            break;
        }
    }

    if frame.last() == Some(&b'\n') {
        frame.pop();
        if frame.last() == Some(&b'\r') {
            frame.pop();
        }
    }
    Ok(Some(frame))
}

/// Discards bytes through the next newline, or to EOF, one buffer at a time.
async fn drain_line<R>(reader: &mut R) -> Result<(), std::io::Error>
where
    R: AsyncBufRead + Unpin,
{
    loop {
        let buffer = reader.fill_buf().await?;
        if buffer.is_empty() {
            return Ok(());
        }
        match buffer.iter().position(|&byte| byte == b'\n') {
            Some(index) => {
                reader.consume(index + 1);
                return Ok(());
            }
            None => {
                let length = buffer.len();
                reader.consume(length);
            }
        }
    }
}

/// Recovers a request id from the leading bytes of an oversized frame.
///
/// Only a member literally named `id` on the top-level object is recoverable,
/// and only when its value is a non-negative integer. Occurrences inside
/// strings, nested objects, or arrays are ignored.
fn recover_id(frame: &[u8]) -> Option<u64> {
    let mut depth = 0usize;
    let mut index = 0usize;
    while index < frame.len() {
        match frame[index] {
            b'"' => {
                let close = string_end(frame, index + 1)?;
                if depth == 1 {
                    let mut cursor = skip_whitespace(frame, close + 1);
                    if frame.get(cursor) == Some(&b':') && &frame[index + 1..close] == b"id" {
                        cursor = skip_whitespace(frame, cursor + 1);
                        let start = cursor;
                        while frame.get(cursor).is_some_and(|byte| byte.is_ascii_digit()) {
                            cursor += 1;
                        }
                        if cursor > start {
                            return std::str::from_utf8(&frame[start..cursor])
                                .ok()?
                                .parse::<u64>()
                                .ok();
                        }
                    }
                }
                index = close + 1;
            }
            b'{' | b'[' => {
                depth += 1;
                index += 1;
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                index += 1;
            }
            _ => index += 1,
        }
    }
    None
}

/// Returns the index of the quote closing the string body starting at `start`.
fn string_end(frame: &[u8], start: usize) -> Option<usize> {
    let mut index = start;
    while index < frame.len() {
        match frame[index] {
            b'\\' => index += 2,
            b'"' => return Some(index),
            _ => index += 1,
        }
    }
    None
}

/// Returns the first index at or after `start` that is not JSON whitespace.
fn skip_whitespace(frame: &[u8], start: usize) -> usize {
    let mut index = start;
    while frame
        .get(index)
        .is_some_and(|&byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r'))
    {
        index += 1;
    }
    index
}
