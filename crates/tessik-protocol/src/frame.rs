//! Newline-delimited JSON framing over any async byte stream.

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

/// Largest frame accepted on either side, measured on the raw line including
/// its trailing newline delimiter.
pub const MAX_FRAME_SIZE: usize = 1024 * 1024;

/// Framing failures.
#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("frame exceeds the 1 MiB limit")]
    TooLarge,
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
/// the delimiter is stripped.
pub async fn read_frame<R>(reader: &mut R) -> Result<Option<Vec<u8>>, FrameError>
where
    R: AsyncBufRead + Unpin,
{
    let mut frame = Vec::new();
    let read = reader.read_until(b'\n', &mut frame).await?;
    if read == 0 {
        return Ok(None);
    }
    if frame.len() > MAX_FRAME_SIZE {
        return Err(FrameError::TooLarge);
    }
    if frame.last() == Some(&b'\n') {
        frame.pop();
        if frame.last() == Some(&b'\r') {
            frame.pop();
        }
    }
    Ok(Some(frame))
}
