//! Git's pkt-line framing: a 4-digit hexadecimal length (counting itself) and the payload.

use crate::{GitError, Result, malformed};

/// The largest total length of one pkt-line, including its 4-byte header.
pub const MAX_PKT_LEN: usize = 65_520;

/// One framed unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pkt<'a> {
    /// `0000`.
    Flush,
    /// `0001`.
    Delimiter,
    /// A data line.
    Data(&'a [u8]),
}

/// Appends a data pkt-line.
///
/// # Errors
/// If `data` does not fit in one pkt-line.
pub fn push_data(out: &mut Vec<u8>, data: &[u8]) -> Result<()> {
    let total = data.len() + 4;
    if total > MAX_PKT_LEN {
        return Err(GitError::Limit(format!("pkt-line of {total} bytes")));
    }
    out.extend_from_slice(format!("{total:04x}").as_bytes());
    out.extend_from_slice(data);
    Ok(())
}

/// Appends a flush packet.
pub fn push_flush(out: &mut Vec<u8>) {
    out.extend_from_slice(b"0000");
}

/// Reads pkt-lines from a byte slice.
#[derive(Debug, Clone)]
pub struct PktReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> PktReader<'a> {
    #[must_use]
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// The bytes after the last pkt-line read.
    #[must_use]
    pub fn remainder(&self) -> &'a [u8] {
        &self.data[self.pos..]
    }

    /// Whether every byte has been read.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pos >= self.data.len()
    }

    /// Reads the next pkt-line, or `None` at the end of the input.
    ///
    /// # Errors
    /// If the length header is malformed or the payload is truncated.
    pub fn next_pkt(&mut self) -> Result<Option<Pkt<'a>>> {
        if self.is_empty() {
            return Ok(None);
        }
        let header = self
            .data
            .get(self.pos..self.pos + 4)
            .ok_or_else(|| malformed("pkt-line header is truncated"))?;
        let header = std::str::from_utf8(header)
            .ok()
            .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(|| malformed("pkt-line length is not hexadecimal"))?;
        let len = usize::from_str_radix(header, 16)
            .map_err(|_| malformed("pkt-line length is not hexadecimal"))?;
        self.pos += 4;
        match len {
            0 => Ok(Some(Pkt::Flush)),
            1 => Ok(Some(Pkt::Delimiter)),
            2 | 3 => Err(malformed(format!("pkt-line length {len} is reserved"))),
            _ => {
                let end = self.pos + (len - 4);
                let payload = self
                    .data
                    .get(self.pos..end)
                    .ok_or_else(|| malformed("pkt-line payload is truncated"))?;
                self.pos = end;
                Ok(Some(Pkt::Data(payload)))
            }
        }
    }
}

/// Strips one trailing newline, as Git does for text lines.
#[must_use]
pub fn trim_newline(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\n").unwrap_or(line)
}
