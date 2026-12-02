use crate::codes::{HOST_RC_PARSE_ERROR, HOST_RC_UNKNOWN_METHOD, HOST_RC_UNSUPPORTED_VERSION};
use crate::gateway::McpGateway;
use crate::wire::{
    Request, WireError, decode_request_envelope, encode_dispatch_reply, encode_error, encode_ok,
};
use penumbra_core::core_types::StateDomain;

/// The host side of a byte transport: turns a request message from a guest into a reply message.
///
/// It owns the guest's [`McpGateway`], so the capability token stays on the host. A transport
/// (for example `virtio-vsock`) only moves bytes in and out.
#[derive(Debug)]
pub struct GuestProxy<D: StateDomain> {
    gateway: McpGateway<D>,
}

impl<D: StateDomain> GuestProxy<D> {
    #[must_use]
    pub fn new(gateway: McpGateway<D>) -> Self {
        Self { gateway }
    }

    #[must_use]
    pub fn gateway(&self) -> &McpGateway<D> {
        &self.gateway
    }

    /// Handles one request message and returns the response message. It never fails: anything
    /// wrong with the request becomes an error response, so a hostile guest cannot stop the host.
    pub async fn handle(&mut self, request: &[u8]) -> Vec<u8> {
        let envelope = match decode_request_envelope(request) {
            Ok(e) => e,
            Err(e @ WireError::UnsupportedVersion { .. }) => {
                return encode_error(0, HOST_RC_UNSUPPORTED_VERSION, &e.to_string());
            }
            // The id is unknown when the message cannot be read at all.
            Err(e) => return encode_error(0, HOST_RC_PARSE_ERROR, &e.to_string()),
        };
        let id = envelope.request_id;
        let parsed = match Request::from_parts(&envelope.method, &envelope.payload) {
            Ok(r) => r,
            Err(WireError::UnknownMethod(m)) => {
                return encode_error(id, HOST_RC_UNKNOWN_METHOD, &format!("unknown method '{m}'"));
            }
            Err(e) => return encode_error(id, HOST_RC_PARSE_ERROR, &e.to_string()),
        };
        match parsed {
            Request::ReadState => encode_ok(id, self.gateway.read_state().as_bytes()),
            Request::DispatchAction { tool, args_json } => {
                match self.gateway.dispatch_action(&tool, &args_json).await {
                    Ok(reply) => encode_ok(
                        id,
                        &encode_dispatch_reply(reply.awaiting_approval, &reply.outcome_json),
                    ),
                    Err(e) => encode_error(id, e.code, &e.message),
                }
            }
        }
    }
}
