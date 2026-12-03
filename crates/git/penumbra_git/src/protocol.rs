//! Smart HTTP message bodies (protocol v0/v1, SHA-1 object format).
//!
//! Both directions are here, so the client and the in-memory test server share one definition.

use crate::object::ObjectId;
use crate::pktline::{Pkt, PktReader, push_data, push_flush, trim_newline};
use crate::remote::GitService;
use crate::{GitError, Result, malformed};

/// The agent string sent in capability lists.
pub const AGENT: &str = "agent=penumbra";

/// A parsed ref advertisement.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Advertisement {
    /// `(ref name, id)` pairs, without the `capabilities^{}` placeholder of an empty repository.
    pub refs: Vec<(String, ObjectId)>,
    pub capabilities: Vec<String>,
}

impl Advertisement {
    /// The id of `name`, if advertised.
    #[must_use]
    pub fn find(&self, name: &str) -> Option<ObjectId> {
        self.refs.iter().find(|(n, _)| n == name).map(|(_, id)| *id)
    }

    /// Whether the server advertised a capability (with or without a `=value`).
    #[must_use]
    pub fn has_capability(&self, name: &str) -> bool {
        self.capabilities
            .iter()
            .any(|c| c == name || c.strip_prefix(name).is_some_and(|r| r.starts_with('=')))
    }
}

/// Builds the body of `GET info/refs`'s response, as a server.
///
/// # Errors
/// If a line does not fit a pkt-line.
pub fn encode_advertisement(
    service: GitService,
    refs: &[(String, ObjectId)],
    capabilities: &[&str],
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    push_data(
        &mut out,
        format!("# service={}\n", service.name()).as_bytes(),
    )?;
    push_flush(&mut out);
    let caps = capabilities.join(" ");
    if refs.is_empty() {
        let line = format!("{} capabilities^{{}}\0{caps}\n", ObjectId::ZERO);
        push_data(&mut out, line.as_bytes())?;
    }
    for (i, (name, id)) in refs.iter().enumerate() {
        let line = if i == 0 {
            format!("{id} {name}\0{caps}\n")
        } else {
            format!("{id} {name}\n")
        };
        push_data(&mut out, line.as_bytes())?;
    }
    push_flush(&mut out);
    Ok(out)
}

/// Parses the response of `GET info/refs?service=...`.
///
/// # Errors
/// If the response is not a Smart HTTP advertisement for `service`.
pub fn parse_advertisement(body: &[u8], service: GitService) -> Result<Advertisement> {
    let mut reader = PktReader::new(body);
    match reader.next_pkt()? {
        Some(Pkt::Data(line)) if trim_newline(line).starts_with(b"# service=") => {
            let name = &trim_newline(line)[b"# service=".len()..];
            if name != service.name().as_bytes() {
                return Err(malformed("advertisement is for a different service"));
            }
        }
        _ => {
            return Err(malformed(
                "response is not a Smart HTTP advertisement (is the URL a Git repository?)",
            ));
        }
    }
    match reader.next_pkt()? {
        Some(Pkt::Flush) => {}
        _ => {
            return Err(malformed(
                "advertisement has no flush after the service line",
            ));
        }
    }
    let mut advert = Advertisement::default();
    let mut first = true;
    loop {
        match reader.next_pkt()? {
            Some(Pkt::Data(line)) => {
                let line = trim_newline(line);
                if line.starts_with(b"version ") {
                    continue;
                }
                let (head, caps) = match line.iter().position(|b| *b == 0) {
                    Some(i) => (&line[..i], Some(&line[i + 1..])),
                    None => (line, None),
                };
                if first {
                    if let Some(caps) = caps {
                        let caps = std::str::from_utf8(caps)
                            .map_err(|_| malformed("capabilities are not text"))?;
                        advert.capabilities = caps.split_whitespace().map(str::to_string).collect();
                    }
                    first = false;
                }
                let text =
                    std::str::from_utf8(head).map_err(|_| malformed("ref line is not text"))?;
                let (id, name) = text
                    .split_once(' ')
                    .ok_or_else(|| malformed("ref line has no name"))?;
                if name == "capabilities^{}" {
                    continue;
                }
                advert
                    .refs
                    .push((name.to_string(), ObjectId::from_hex(id)?));
            }
            Some(Pkt::Flush) | None => break,
            Some(Pkt::Delimiter) => return Err(malformed("unexpected delimiter in advertisement")),
        }
    }
    Ok(advert)
}

/// One ref update in a push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefUpdate {
    pub old: ObjectId,
    pub new: ObjectId,
    pub name: String,
}

/// Builds the `git-receive-pack` request body: the update command and the pack.
///
/// # Errors
/// If the command does not fit a pkt-line.
pub fn encode_receive_pack_request(update: &RefUpdate, pack: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let line = format!(
        "{} {} {}\0 report-status {AGENT}",
        update.old, update.new, update.name
    );
    push_data(&mut out, line.as_bytes())?;
    push_flush(&mut out);
    out.extend_from_slice(pack);
    Ok(out)
}

/// A parsed `git-receive-pack` request, for servers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceivePackRequest {
    pub updates: Vec<RefUpdate>,
    pub capabilities: Vec<String>,
    /// The bytes after the commands: the pack, or nothing when only deleting.
    pub pack: Vec<u8>,
}

/// Parses a `git-receive-pack` request body.
///
/// # Errors
/// If a command is malformed.
pub fn parse_receive_pack_request(body: &[u8]) -> Result<ReceivePackRequest> {
    let mut reader = PktReader::new(body);
    let mut updates = Vec::new();
    let mut capabilities = Vec::new();
    loop {
        match reader.next_pkt()? {
            Some(Pkt::Data(line)) => {
                let line = trim_newline(line);
                let (command, caps) = match line.iter().position(|b| *b == 0) {
                    Some(i) => (&line[..i], Some(&line[i + 1..])),
                    None => (line, None),
                };
                if let Some(caps) = caps {
                    let caps = std::str::from_utf8(caps).map_err(|_| malformed("caps not text"))?;
                    capabilities = caps.split_whitespace().map(str::to_string).collect();
                }
                let text =
                    std::str::from_utf8(command).map_err(|_| malformed("command not text"))?;
                let mut parts = text.splitn(3, ' ');
                let (Some(old), Some(new), Some(name)) = (parts.next(), parts.next(), parts.next())
                else {
                    return Err(malformed("receive-pack command needs three fields"));
                };
                updates.push(RefUpdate {
                    old: ObjectId::from_hex(old)?,
                    new: ObjectId::from_hex(new)?,
                    name: name.to_string(),
                });
            }
            Some(Pkt::Flush) => break,
            _ => return Err(malformed("receive-pack commands end without a flush")),
        }
    }
    Ok(ReceivePackRequest {
        updates,
        capabilities,
        pack: reader.remainder().to_vec(),
    })
}

/// The per-ref outcome in a `report-status` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportStatus {
    pub unpack_error: Option<String>,
    /// `(ref, error)`; `error` is `None` for `ok`.
    pub refs: Vec<(String, Option<String>)>,
}

/// Builds a `report-status` response, as a server.
///
/// # Errors
/// If a line does not fit a pkt-line.
pub fn encode_report_status(status: &ReportStatus) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    match &status.unpack_error {
        None => push_data(&mut out, b"unpack ok\n")?,
        Some(e) => push_data(&mut out, format!("unpack {e}\n").as_bytes())?,
    }
    for (name, error) in &status.refs {
        match error {
            None => push_data(&mut out, format!("ok {name}\n").as_bytes())?,
            Some(e) => push_data(&mut out, format!("ng {name} {e}\n").as_bytes())?,
        }
    }
    push_flush(&mut out);
    Ok(out)
}

/// Parses a `report-status` response and turns any failure into an error.
///
/// # Errors
/// If the server could not unpack, rejected a ref, or sent something else.
pub fn check_report_status(body: &[u8], expected_ref: &str) -> Result<()> {
    let mut reader = PktReader::new(body);
    let mut unpacked = false;
    let mut accepted = false;
    while let Some(pkt) = reader.next_pkt()? {
        let Pkt::Data(line) = pkt else { break };
        let text = String::from_utf8_lossy(trim_newline(line)).into_owned();
        if let Some(rest) = text.strip_prefix("unpack ") {
            if rest != "ok" {
                return Err(GitError::Remote(format!("remote could not unpack: {rest}")));
            }
            unpacked = true;
        } else if let Some(name) = text.strip_prefix("ok ") {
            accepted |= name == expected_ref;
        } else if let Some(rest) = text.strip_prefix("ng ") {
            return Err(GitError::Rejected(format!("remote rejected {rest}")));
        }
    }
    if unpacked && accepted {
        Ok(())
    } else {
        Err(GitError::Remote(
            "remote did not confirm the update (no report-status)".into(),
        ))
    }
}

/// Builds the `git-upload-pack` request body.
///
/// # Errors
/// If a line does not fit a pkt-line.
pub fn encode_upload_pack_request(want: &ObjectId, haves: &[ObjectId]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    push_data(
        &mut out,
        format!("want {want} side-band-64k ofs-delta no-progress {AGENT}\n").as_bytes(),
    )?;
    push_flush(&mut out);
    for have in haves {
        push_data(&mut out, format!("have {have}\n").as_bytes())?;
    }
    push_data(&mut out, b"done\n")?;
    Ok(out)
}

/// A parsed `git-upload-pack` request, for servers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadPackRequest {
    pub wants: Vec<ObjectId>,
    pub haves: Vec<ObjectId>,
}

/// Parses a `git-upload-pack` request body.
///
/// # Errors
/// If a line is malformed.
pub fn parse_upload_pack_request(body: &[u8]) -> Result<UploadPackRequest> {
    let mut reader = PktReader::new(body);
    let mut wants = Vec::new();
    let mut haves = Vec::new();
    while let Some(pkt) = reader.next_pkt()? {
        let Pkt::Data(line) = pkt else { continue };
        let line = trim_newline(line);
        let text = std::str::from_utf8(line).map_err(|_| malformed("request not text"))?;
        if let Some(rest) = text.strip_prefix("want ") {
            let id = rest.split_whitespace().next().unwrap_or("");
            wants.push(ObjectId::from_hex(id)?);
        } else if let Some(rest) = text.strip_prefix("have ") {
            haves.push(ObjectId::from_hex(rest.trim())?);
        }
    }
    Ok(UploadPackRequest { wants, haves })
}

/// Builds a `git-upload-pack` response: `NAK`, then the pack on side-band channel 1.
///
/// # Errors
/// If the pack cannot be framed.
pub fn encode_upload_pack_response(pack: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    push_data(&mut out, b"NAK\n")?;
    for chunk in pack.chunks(65_000) {
        let mut framed = Vec::with_capacity(chunk.len() + 1);
        framed.push(1);
        framed.extend_from_slice(chunk);
        push_data(&mut out, &framed)?;
    }
    push_flush(&mut out);
    Ok(out)
}

/// Extracts the pack from a `git-upload-pack` response.
///
/// # Errors
/// If the server reports an error on the side-band or sends no pack.
pub fn parse_upload_pack_response(body: &[u8]) -> Result<Vec<u8>> {
    let mut reader = PktReader::new(body);
    let mut pack = Vec::new();
    while let Some(pkt) = reader.next_pkt()? {
        let Pkt::Data(line) = pkt else { continue };
        if pack.is_empty() && (line.starts_with(b"NAK") || line.starts_with(b"ACK ")) {
            continue;
        }
        match line.split_first() {
            Some((1, data)) => pack.extend_from_slice(data),
            Some((2, _)) => {}
            Some((3, message)) => {
                return Err(GitError::Remote(format!(
                    "remote: {}",
                    String::from_utf8_lossy(trim_newline(message))
                )));
            }
            _ if line.starts_with(b"ERR ") => {
                return Err(GitError::Remote(
                    String::from_utf8_lossy(trim_newline(&line[4..])).into_owned(),
                ));
            }
            _ => return Err(malformed("unexpected line in upload-pack response")),
        }
    }
    if pack.is_empty() {
        return Err(GitError::Remote("remote sent no pack".into()));
    }
    Ok(pack)
}
