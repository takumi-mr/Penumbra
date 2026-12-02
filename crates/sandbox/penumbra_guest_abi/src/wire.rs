//! The two guest calls as Cap'n Proto messages (`penumbra_ipc`'s `Message`).
//!
//! | Call | Request method | Request payload | Ok payload |
//! | --- | --- | --- | --- |
//! | `dispatch-action` | `mcp.dispatch-action` | `u32` LE tool length, tool, args JSON | `u8` awaiting flag, outcome JSON |
//! | `read-state` | `mcp.read-state` | empty | state JSON |
//!
//! Failures are `Response.error` with the code of [`crate::codes`]. The schema's code is a
//! `UInt16`, so the signed codes travel as their 16-bit two's complement.
//!
//! Messages are read from untrusted guests: sizes and traversal are bounded before parsing.

use capnp::message::{Builder, ReaderOptions};
use penumbra_ipc::ipc_capnp::{message, response};
use thiserror::Error;

pub const METHOD_DISPATCH_ACTION: &str = "mcp.dispatch-action";
pub const METHOD_READ_STATE: &str = "mcp.read-state";

/// Current wire protocol version, carried in `Message.endpoint` so incompatible guests and hosts
/// fail fast without changing `ipc.capnp`.
pub const WIRE_VERSION: u32 = 1;

/// The largest message accepted from a peer.
pub const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum WireError {
    #[error("message of {0} bytes exceeds the {MAX_MESSAGE_BYTES} byte limit")]
    TooLarge(usize),
    #[error("malformed message: {0}")]
    Malformed(String),
    #[error("expected a {expected}, got another kind of message")]
    WrongKind { expected: &'static str },
    #[error("unknown method '{0}'")]
    UnknownMethod(String),
    #[error("unsupported wire version {got} (expected {expected})")]
    UnsupportedVersion { expected: u32, got: u32 },
}

fn malformed(e: impl std::fmt::Display) -> WireError {
    WireError::Malformed(e.to_string())
}

/// A decoded guest call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    DispatchAction { tool: String, args_json: String },
    ReadState,
}

/// A request as it arrived: the wire version, the id, the method name and the raw payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestEnvelope {
    pub wire_version: u32,
    pub request_id: u64,
    pub method: String,
    pub payload: Vec<u8>,
}

/// The error a peer reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteError {
    pub code: i32,
    pub message: String,
}

fn to_bytes(builder: &Builder<capnp::message::HeapAllocator>) -> Vec<u8> {
    capnp::serialize::write_message_to_words(builder)
}

fn reader_options() -> ReaderOptions {
    let mut options = ReaderOptions::new();
    options.traversal_limit_in_words(Some(MAX_MESSAGE_BYTES / 8));
    options.nesting_limit(16);
    options
}

fn read(
    bytes: &[u8],
) -> Result<capnp::message::Reader<impl capnp::message::ReaderSegments + '_>, WireError> {
    if bytes.len() > MAX_MESSAGE_BYTES {
        return Err(WireError::TooLarge(bytes.len()));
    }
    // `read_message` copies into 8-byte-aligned storage. Reading the slice in place would fail
    // whenever the buffer from the transport is not 8-byte aligned.
    let mut slice = bytes;
    capnp::serialize::read_message(&mut slice, reader_options()).map_err(malformed)
}

impl Request {
    fn method_and_payload(&self) -> (&'static str, Vec<u8>) {
        match self {
            Self::DispatchAction { tool, args_json } => {
                let mut payload = Vec::with_capacity(4 + tool.len() + args_json.len());
                // A tool name longer than u32::MAX cannot exist within MAX_MESSAGE_BYTES.
                payload.extend_from_slice(
                    &u32::try_from(tool.len()).unwrap_or(u32::MAX).to_le_bytes(),
                );
                payload.extend_from_slice(tool.as_bytes());
                payload.extend_from_slice(args_json.as_bytes());
                (METHOD_DISPATCH_ACTION, payload)
            }
            Self::ReadState => (METHOD_READ_STATE, Vec::new()),
        }
    }

    /// Interprets a method name and payload.
    ///
    /// # Errors
    /// [`WireError::UnknownMethod`] or [`WireError::Malformed`].
    pub fn from_parts(method: &str, payload: &[u8]) -> Result<Self, WireError> {
        match method {
            METHOD_READ_STATE => Ok(Self::ReadState),
            METHOD_DISPATCH_ACTION => {
                let (len, rest) = payload.split_first_chunk::<4>().ok_or_else(|| {
                    malformed("dispatch payload is shorter than its length prefix")
                })?;
                let tool_len = u32::from_le_bytes(*len) as usize;
                if tool_len > rest.len() {
                    return Err(malformed("tool length runs past the payload"));
                }
                let (tool, args) = rest.split_at(tool_len);
                Ok(Self::DispatchAction {
                    tool: String::from_utf8(tool.to_vec()).map_err(malformed)?,
                    args_json: String::from_utf8(args.to_vec()).map_err(malformed)?,
                })
            }
            other => Err(WireError::UnknownMethod(other.to_string())),
        }
    }
}

/// Encodes a request.
#[must_use]
pub fn encode_request(request_id: u64, request: &Request) -> Vec<u8> {
    let (method, payload) = request.method_and_payload();
    let mut builder = Builder::new_default();
    {
        let mut msg = builder.init_root::<message::Builder<'_>>();
        msg.set_request_id(request_id);
        msg.set_endpoint(WIRE_VERSION);
        let mut req = msg.init_body().init_request();
        req.set_method(method);
        req.set_payload(&payload);
    }
    to_bytes(&builder)
}

/// Decodes the envelope of a request without interpreting the method.
///
/// # Errors
/// [`WireError::TooLarge`], [`WireError::Malformed`], [`WireError::UnsupportedVersion`] or
/// [`WireError::WrongKind`].
pub fn decode_request_envelope(bytes: &[u8]) -> Result<RequestEnvelope, WireError> {
    let reader = read(bytes)?;
    let msg = reader
        .get_root::<message::Reader<'_>>()
        .map_err(malformed)?;
    let wire_version = msg.get_endpoint();
    if wire_version != WIRE_VERSION {
        return Err(WireError::UnsupportedVersion {
            expected: WIRE_VERSION,
            got: wire_version,
        });
    }
    let request_id = msg.get_request_id();
    let message::body::Request(req) = msg.get_body().which().map_err(malformed)? else {
        return Err(WireError::WrongKind {
            expected: "request",
        });
    };
    let req = req.map_err(malformed)?;
    Ok(RequestEnvelope {
        wire_version,
        request_id,
        method: req
            .get_method()
            .map_err(malformed)?
            .to_str()
            .map_err(malformed)?
            .to_string(),
        payload: req.get_payload().map_err(malformed)?.to_vec(),
    })
}

/// Encodes a successful response.
#[must_use]
pub fn encode_ok(request_id: u64, payload: &[u8]) -> Vec<u8> {
    let mut builder = Builder::new_default();
    {
        let mut msg = builder.init_root::<message::Builder<'_>>();
        msg.set_request_id(request_id);
        msg.set_endpoint(WIRE_VERSION);
        msg.init_body().init_response().set_ok(payload);
    }
    to_bytes(&builder)
}

/// Encodes a failed response.
#[must_use]
pub fn encode_error(request_id: u64, code: i32, text: &str) -> Vec<u8> {
    let mut builder = Builder::new_default();
    {
        let mut msg = builder.init_root::<message::Builder<'_>>();
        msg.set_request_id(request_id);
        msg.set_endpoint(WIRE_VERSION);
        let mut err = msg.init_body().init_response().init_error();
        // The schema's code is 16 bits; the signed codes are small.
        err.set_code(u16::from_ne_bytes(
            i16::try_from(code).unwrap_or(i16::MIN).to_ne_bytes(),
        ));
        err.set_message(text);
    }
    to_bytes(&builder)
}

/// A decoded response: the request id it answers, and the payload or the remote error.
pub type DecodedResponse = (u64, Result<Vec<u8>, RemoteError>);

/// Decodes a response.
///
/// # Errors
/// [`WireError::TooLarge`], [`WireError::Malformed`], [`WireError::UnsupportedVersion`] or
/// [`WireError::WrongKind`].
pub fn decode_response(bytes: &[u8]) -> Result<DecodedResponse, WireError> {
    let reader = read(bytes)?;
    let msg = reader
        .get_root::<message::Reader<'_>>()
        .map_err(malformed)?;
    let wire_version = msg.get_endpoint();
    if wire_version != WIRE_VERSION {
        return Err(WireError::UnsupportedVersion {
            expected: WIRE_VERSION,
            got: wire_version,
        });
    }
    let request_id = msg.get_request_id();
    let message::body::Response(resp) = msg.get_body().which().map_err(malformed)? else {
        return Err(WireError::WrongKind {
            expected: "response",
        });
    };
    let resp = resp.map_err(malformed)?;
    let outcome = match resp.which().map_err(malformed)? {
        response::Ok(data) => Ok(data.map_err(malformed)?.to_vec()),
        response::Error(err) => {
            let err = err.map_err(malformed)?;
            Err(RemoteError {
                code: i32::from(i16::from_ne_bytes(err.get_code().to_ne_bytes())),
                message: err
                    .get_message()
                    .map_err(malformed)?
                    .to_str()
                    .map_err(malformed)?
                    .to_string(),
            })
        }
    };
    Ok((request_id, outcome))
}

/// Encodes the ok payload of `dispatch-action`.
#[must_use]
pub fn encode_dispatch_reply(awaiting_approval: bool, outcome_json: &str) -> Vec<u8> {
    let mut payload = Vec::with_capacity(1 + outcome_json.len());
    payload.push(u8::from(awaiting_approval));
    payload.extend_from_slice(outcome_json.as_bytes());
    payload
}

/// Decodes the ok payload of `dispatch-action`.
///
/// # Errors
/// [`WireError::Malformed`].
pub fn decode_dispatch_reply(payload: &[u8]) -> Result<(bool, String), WireError> {
    let (flag, json) = payload
        .split_first()
        .ok_or_else(|| malformed("empty dispatch reply"))?;
    Ok((
        *flag != 0,
        String::from_utf8(json.to_vec()).map_err(malformed)?,
    ))
}
