# ADR-0066: A tier-independent guest ABI: shared gateway, Cap'n Proto wire format, host proxy and guest SDK

- **Status:** Accepted
- **Date:** 2026-12-02
- **Related:** ADR-0025 (`penumbra:os` WIT), ADR-0054 (Cap'n Proto IPC), ADR-0060 (hybrid sandboxing, proposed), ADR-0064 (`SandboxBackend`), AGENTS.md invariant 1, `TODO.md` `feat/guest-sdk-abi`

## Context

ADR-0060 section 2 asks for one guest interface on every tier. On the Wasm tier, the two `penumbra:os/mcp` calls (`dispatch-action`, `read-state`) are component-model host functions whose implementation lives inside `penumbra_wasm`. A microVM tier has no host functions: the same calls must cross a byte transport such as `virtio-vsock`, and must reach the same logic so that capability checks, guards and approval freezing behave identically.

No VM exists yet, so this ADR fixes only what does not depend on one.

## Decision

- **A new crate, `penumbra_guest_abi`**, above the store and below the tiers. It depends on `penumbra_store`, `penumbra_ipc`, `penumbra_core` and `penumbra_capability`, and not on Wasmtime.
- **`McpGateway<D>` is the single implementation of the two calls.** It holds the agent id, the `CapabilityToken`, the active branch and the store handle. The Wasm component path now calls it (blocking on the runtime from its blocking thread), so the Wasm and wire paths cannot drift. The core-module path keeps its own host functions for now.
- **The wire format reuses `ipc.capnp`'s `Message`** (ADR-0054), with no schema change and no regeneration.
  - Method names are `mcp.dispatch-action` and `mcp.read-state`.
  - Payloads are small fixed layouts, with JSON only where the WIT also carries JSON (arguments, outcome, state). They are documented in `wire.rs`.
  - The schema's `UInt16` error code carries the signed codes as 16-bit two's complement.
  - Messages from a guest are bounded: 4 MiB, a traversal limit and a nesting limit.
- **`GuestProxy<D>` is the host side of a transport.** It turns request bytes into response bytes and never fails: malformed bytes, a wrong message kind, an unknown method or a bad payload become error responses, so a hostile guest cannot stop the host.
- **`GuestSdk<T: GuestTransport>` is the guest side**, with the same two calls as the WIT interface over a synchronous round trip. It checks that the reply answers its request.
- **Error codes are shared** (`codes`), with `-6` added for an unknown method. `penumbra_wasm::sandbox` re-exports the existing constants, so callers are unchanged.
- **The token never crosses the transport.** It exists only in the gateway on the host.

Rejected alternatives:

- **Defining new capnp types per call.** It needs the code generator (Nix) for little gain at this size. Typed messages can replace the byte layouts later behind the same functions.
- **Putting the gateway in `penumbra_wasm`.** A microVM backend would depend on Wasmtime.
- **An async guest SDK.** A guest that blocks on each call matches a Wasm host call; async can be added over the same transport.

## Consequences

- A microVM backend only needs a transport: it feeds vsock bytes to `GuestProxy::handle` and gives the guest a `GuestTransport`. Guest code against `GuestSdk` does not change between tiers.
- The guest SDK is host-native Rust over a trait. A `wasm32` guest still uses `wit-bindgen`; packaging the SDK for guest images is later work.
- The core-module host functions still duplicate the dispatch logic, and the Wasm-side and wire-side gateways are covered by separate tests. Moving the core-module path onto the gateway is left as follow-up.
- Byte layouts in `wire.rs` are a protocol: changing them breaks guests. Versioning is not defined yet.
