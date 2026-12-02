use crate::gateway::{DispatchReply, GatewayError};
use crate::wire::{Request, WireError, decode_dispatch_reply, decode_response, encode_request};
use thiserror::Error;

/// The transport failed to carry a message (the channel closed, the VM went away).
#[derive(Debug, Error)]
#[error("transport failure: {0}")]
pub struct TransportError(pub String);

/// A synchronous round trip to the host. The guest blocks until the reply arrives, as it does on
/// a Wasm host call. Implementations carry the bytes over `virtio-vsock` or similar.
pub trait GuestTransport {
    /// Sends one request message and returns the reply message.
    ///
    /// # Errors
    /// [`TransportError`] if the bytes could not be exchanged.
    fn round_trip(&mut self, request: &[u8]) -> Result<Vec<u8>, TransportError>;
}

/// Why an SDK call failed.
#[derive(Debug, Error)]
pub enum SdkError {
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error("bad reply from the host: {0}")]
    Wire(#[from] WireError),
    #[error("the host answered request {got} instead of {expected}")]
    MismatchedReply { expected: u64, got: u64 },
    /// The host refused or failed the call, with a code from `penumbra_guest_abi::codes`.
    #[error("host error {}: {}", .0.code, .0.message)]
    Host(GatewayError),
}

/// The guest-side view of `penumbra:os/mcp`: the same two calls as the WIT interface, over any
/// transport. Guest code written against it does not change between tiers.
#[derive(Debug)]
pub struct GuestSdk<T: GuestTransport> {
    transport: T,
    next_id: u64,
}

impl<T: GuestTransport> GuestSdk<T> {
    #[must_use]
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            next_id: 1,
        }
    }

    fn call(&mut self, request: &Request) -> Result<Vec<u8>, SdkError> {
        let id = self.next_id;
        self.next_id += 1;
        let reply = self.transport.round_trip(&encode_request(id, request))?;
        let (got, outcome) = decode_response(&reply)?;
        if got != id {
            return Err(SdkError::MismatchedReply { expected: id, got });
        }
        outcome.map_err(|e| {
            SdkError::Host(GatewayError {
                code: e.code,
                message: e.message,
            })
        })
    }

    /// `dispatch-action`: runs an MCP tool call under the capability the host holds for this guest.
    ///
    /// # Errors
    /// [`SdkError`]: transport, wire, or a refusal from the host.
    pub fn dispatch_action(
        &mut self,
        tool: &str,
        args_json: &str,
    ) -> Result<DispatchReply, SdkError> {
        let payload = self.call(&Request::DispatchAction {
            tool: tool.to_string(),
            args_json: args_json.to_string(),
        })?;
        let (awaiting_approval, outcome_json) = decode_dispatch_reply(&payload)?;
        Ok(DispatchReply {
            awaiting_approval,
            outcome_json,
        })
    }

    /// `read-state`: the guest's branch draft if it has one, otherwise `Main`, as JSON.
    ///
    /// # Errors
    /// [`SdkError`].
    pub fn read_state(&mut self) -> Result<String, SdkError> {
        let payload = self.call(&Request::ReadState)?;
        String::from_utf8(payload).map_err(|e| SdkError::Wire(WireError::Malformed(e.to_string())))
    }
}
