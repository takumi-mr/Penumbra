//! A minimal HTTP/1.1 client for Firecracker's API socket.
//!
//! Firecracker's API is a handful of JSON `PUT`s. Each request opens a connection, sends one
//! request with `Connection: close`, and reads the reply to the end.

use penumbra_microvm::VmmError;
use serde_json::Value;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

const IO_TIMEOUT: Duration = Duration::from_secs(10);
/// A reply larger than this is not an API reply.
const MAX_REPLY_BYTES: u64 = 64 * 1024;

fn io(e: impl std::fmt::Display) -> VmmError {
    VmmError::Io(e.to_string())
}

/// Sends `method path` with a JSON body, and returns `Ok(())` for a 2xx reply.
///
/// # Errors
/// [`VmmError::Api`] with Firecracker's fault message for a non-2xx reply, or [`VmmError::Io`].
pub fn request(
    socket: &Path,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<(), VmmError> {
    let mut stream = UnixStream::connect(socket).map_err(io)?;
    stream.set_read_timeout(Some(IO_TIMEOUT)).map_err(io)?;
    stream.set_write_timeout(Some(IO_TIMEOUT)).map_err(io)?;

    let body = body.map(Value::to_string).unwrap_or_default();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).map_err(io)?;
    stream.write_all(body.as_bytes()).map_err(io)?;

    let (status, reply_body) = read_reply(&mut stream)?;
    if (200..300).contains(&status) {
        Ok(())
    } else {
        Err(VmmError::Api {
            status,
            message: fault_message(&reply_body),
        })
    }
}

/// Reads one reply: the head, then exactly `Content-Length` body bytes.
///
/// The VMM does not close the connection after replying, so the reply cannot be read to the end.
fn read_reply(stream: &mut impl Read) -> Result<(u16, Vec<u8>), VmmError> {
    let mut data = Vec::new();
    let mut chunk = [0u8; 1024];
    let head_end = loop {
        if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if data.len() as u64 > MAX_REPLY_BYTES {
            return Err(io("the VMM's reply head is too long"));
        }
        let n = stream.read(&mut chunk).map_err(io)?;
        if n == 0 {
            return Err(io("the VMM closed the connection before replying"));
        }
        data.extend_from_slice(&chunk[..n]);
    };
    let (status, content_length) = parse_head(&data[..head_end])?;
    if content_length as u64 > MAX_REPLY_BYTES {
        return Err(io("the VMM's reply body is too long"));
    }
    let body_start = head_end + 4;
    while data.len() < body_start + content_length {
        let n = stream.read(&mut chunk).map_err(io)?;
        if n == 0 {
            return Err(io("the VMM closed the connection mid-reply"));
        }
        data.extend_from_slice(&chunk[..n]);
    }
    Ok((
        status,
        data[body_start..body_start + content_length].to_vec(),
    ))
}

/// Parses the status code and `Content-Length` (0 if absent) from a reply head.
fn parse_head(head: &[u8]) -> Result<(u16, usize), VmmError> {
    let head = std::str::from_utf8(head).map_err(io)?;
    let mut lines = head.lines();
    let status_line = lines.next().unwrap_or_default();
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| io(format!("bad status line '{status_line}'")))?;
    let content_length = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
        .map_or(Ok(0), |(_, v)| {
            v.trim()
                .parse::<usize>()
                .map_err(|_| io("bad Content-Length"))
        })?;
    Ok((status, content_length))
}

fn fault_message(body: &[u8]) -> String {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| {
            v.get("fault_message")
                .and_then(Value::as_str)
                .map(String::from)
        })
        .unwrap_or_else(|| String::from_utf8_lossy(body).into_owned())
}
