//! Guest-to-host ABI shared by every sandbox tier (ADR-0060 section 2, ADR-0066).
//!
//! A guest has one way to affect the OS: the two `penumbra:os/mcp` calls, `dispatch-action` and
//! `read-state` (`wit/penumbra-os.wit`). This crate holds everything that does not depend on how
//! a guest is isolated:
//!
//! - [`McpGateway`]: the host-side implementation of the two calls. The Wasm component path calls
//!   it directly; the microVM path reaches it through [`GuestProxy`].
//! - [`wire`]: the same calls as Cap'n Proto messages (`penumbra_ipc`'s `Message`), for a byte
//!   transport such as `virtio-vsock`.
//! - [`GuestProxy`]: the host side of that transport. It decodes a request, calls the gateway and
//!   encodes the reply.
//! - [`GuestSdk`]: the guest side. It exposes the same two calls over any [`GuestTransport`].
//!
//! The host half ([`McpGateway`], [`GuestProxy`]) needs the store and is behind the `host` feature,
//! which is on by default. A guest binary builds with `default-features = false` and gets only
//! the wire format, framing, SDK and workspace sync.
//!
//! The `CapabilityToken` lives only in the gateway, on the host side. It is not in any message
//! (AGENTS.md invariant 1). No transport is implemented here: `virtio-vsock` belongs to the
//! microVM backend.

pub mod codes;
pub mod framing;
#[cfg(feature = "host")]
mod gateway;
#[cfg(feature = "host")]
mod proxy;
mod sdk;
mod types;
pub mod wire;
pub mod workspace;

pub use framing::{FrameError, StreamTransport, read_frame, write_frame};
#[cfg(feature = "host")]
pub use gateway::McpGateway;
#[cfg(feature = "host")]
pub use proxy::GuestProxy;
pub use sdk::{GuestSdk, GuestTransport, SdkError, TransportError};
pub use types::{DispatchReply, GatewayError};
