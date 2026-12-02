//! Length-prefixed frames for byte streams such as `virtio-vsock`.
//!
//! A frame is a `u32` little-endian length followed by that many bytes (one wire message).
//! The length is checked against [`MAX_MESSAGE_BYTES`] before anything is allocated, so a
//! hostile peer cannot make the host reserve memory by lying about it.

use crate::sdk::{GuestTransport, TransportError};
use crate::wire::MAX_MESSAGE_BYTES;
use std::io::{self, Read, Write};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum FrameError {
    #[error("frame of {0} bytes exceeds the {MAX_MESSAGE_BYTES} byte limit")]
    TooLarge(usize),
    #[error("stream ended in the middle of a frame")]
    Truncated,
    #[error("stream error: {0}")]
    Io(#[from] io::Error),
}

/// Writes one frame.
///
/// # Errors
/// [`FrameError::TooLarge`] or an I/O error.
pub fn write_frame(writer: &mut impl Write, payload: &[u8]) -> Result<(), FrameError> {
    if payload.len() > MAX_MESSAGE_BYTES {
        return Err(FrameError::TooLarge(payload.len()));
    }
    let len = u32::try_from(payload.len()).map_err(|_| FrameError::TooLarge(payload.len()))?;
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(payload)?;
    writer.flush()?;
    Ok(())
}

fn is_timeout(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// Reads one frame. `Ok(None)` means the peer closed the stream cleanly between frames.
///
/// A read timeout (a stream with `set_read_timeout`) is reported as an I/O error only while
/// waiting for the first byte of a frame, so a caller can poll. Once a frame has started, the read
/// keeps waiting for the rest, so a timeout never splits a frame.
///
/// # Errors
/// [`FrameError::TooLarge`], [`FrameError::Truncated`] or an I/O error.
pub fn read_frame(reader: &mut impl Read) -> Result<Option<Vec<u8>>, FrameError> {
    let mut len_bytes = [0u8; 4];
    let mut filled = 0;
    while filled < len_bytes.len() {
        match reader.read(&mut len_bytes[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err(FrameError::Truncated),
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if is_timeout(&e) && filled > 0 => {}
            Err(e) => return Err(e.into()),
        }
    }
    let len = u32::from_le_bytes(len_bytes) as usize;
    if len > MAX_MESSAGE_BYTES {
        return Err(FrameError::TooLarge(len));
    }
    let mut payload = vec![0u8; len];
    let mut got = 0;
    while got < len {
        match reader.read(&mut payload[got..]) {
            Ok(0) => return Err(FrameError::Truncated),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted || is_timeout(&e) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(Some(payload))
}

impl FrameError {
    /// Whether this is a read timeout while waiting for the next frame (not a failure).
    #[must_use]
    pub fn is_idle_timeout(&self) -> bool {
        matches!(self, Self::Io(e) if is_timeout(e))
    }
}

/// A [`GuestTransport`] over any byte stream (a `virtio-vsock` socket in a microVM guest).
#[derive(Debug)]
pub struct StreamTransport<S: Read + Write> {
    stream: S,
}

impl<S: Read + Write> StreamTransport<S> {
    #[must_use]
    pub fn new(stream: S) -> Self {
        Self { stream }
    }
}

impl<S: Read + Write> GuestTransport for StreamTransport<S> {
    fn round_trip(&mut self, request: &[u8]) -> Result<Vec<u8>, TransportError> {
        write_frame(&mut self.stream, request).map_err(|e| TransportError(e.to_string()))?;
        read_frame(&mut self.stream)
            .map_err(|e| TransportError(e.to_string()))?
            .ok_or_else(|| TransportError("the host closed the stream".into()))
    }
}
