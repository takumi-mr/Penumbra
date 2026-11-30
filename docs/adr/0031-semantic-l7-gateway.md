# ADR-0031: Semantic L7 gateway with TLS termination, method/argument capability checks, and `.proto`-to-MCP projection

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0001, ADR-0008, ADR-0013, ADR-0016, ADR-0030, `architecture_docs_part3.md` §10.1, `crates/os_core_runtime/src/l7_gateway/`

## Context

ADR-0016 requires a follow-up ADR before implementing the Semantic L7 Gateway. Agents invoking external HTTP and gRPC services need TLS termination, per-method and per-argument-limit capability enforcement, and automatic MCP tool schema generation from `.proto` service definitions—without exposing raw L4 sockets. The design must also align with the layered crate split planned in ADR-0030 so that the gateway can move cleanly into a future `penumbra_net` crate depending only on `penumbra_capability` and `penumbra_core`, without editing the core modules being extracted on a parallel branch.

## Decision

We will implement the Semantic L7 Gateway under `crates/os_core_runtime/src/l7_gateway/` with a strict internal boundary between pure logic and async network I/O:

- **Pure core vs. I/O split:** `proto`, `wire`, `policy`, and `mcp_gen` are pure Rust modules depending only on `capability` and `McpToolSpec` (zero `tokio`, `rustls`, or `hyper` imports) and are verified under Miri. `gateway` contains the async TLS termination and HTTP/1.1 + HTTP/2 (gRPC) proxy built on `tokio`, `rustls`, `tokio-rustls`, and `hyper` 1.x.
- **Pure Rust `.proto` parser and MCP projection:** Parse proto3 `package`, `service`, `rpc`, `message`, `enum`, `map`, `repeated`, `optional`, and `oneof` definitions directly in Rust with no `protoc` binary or C toolchain. Project each RPC into `McpToolSpec` with JSON Schema Draft-07 `input_schema`, embedding configured argument limits (`minimum`, `maximum`, `maxLength`, `maxItems`, `enum`).
- **Method-level and argument-limit capability enforcement:**
  - Map gRPC calls (`/pkg.Service/Method`) and HTTP requests (`METHOD /path`) to capability actions and target resource URIs, then verify the caller's `CapabilityToken` via `CapabilityAuthority::verify` (signature, expiry, subject, allowed actions, resource prefix, side-effect level, and effect budget).
  - Enforce per-method `MethodPolicy` (max body bytes, side-effect level, cost, and `ArgConstraint` bounds on numeric range, string length, array length, allowed values/prefixes, and required fields) plus optional narrower per-call/delegated `ArgConstraint` overrides.
  - Decode gRPC length-prefixed Protobuf wire frames (`application/grpc`) against the parsed `ProtoRegistry` into JSON values in pure Rust so gRPC and HTTP JSON requests share the exact same argument-limit validator.
- **TLS termination and fail-closed proxying:** Terminate inbound TLS with `rustls` (`ring` crypto provider) and `tokio-rustls`, serve HTTP/1.1 and HTTP/2 via `hyper-util`'s auto builder, and reject unauthenticated, unauthorized, over-limit, or malformed requests before opening any upstream connection (returning appropriate HTTP status codes and `grpc-status` headers for gRPC calls).
- **Zero edits to ADR-0030 extraction targets:** Do not modify `capability.rs`, `core_types.rs`, `risk.rs`, or `runtime_model.rs`. L7 argument constraints live in `l7_gateway::policy` alongside `CapabilityAuthority::verify`, keeping `penumbra_capability` minimal and avoiding merge conflicts.

Alternatives rejected:

- **`tonic` + `prost-build` (`build.rs` codegen):** requires an external `protoc` binary and compile-time static types, preventing dynamic runtime ingestion of arbitrary external `.proto` files.
- **Adding L7 argument variants to `CapabilityToken`'s `Caveat` enum now:** would conflict with ADR-0030's `penumbra_capability` split and couple L7 schema concepts into the minimal capability crate.
- **`aws-lc-rs` crypto provider for `rustls`:** requires CMake/NASM build tools on Windows; `ring` builds cleanly across Windows and Linux CI without extra host tooling.

## Consequences

- Pure `.proto` parsing, Protobuf wire decoding, capability + argument-limit enforcement, and MCP schema generation all run under Miri with `unsafe_code = "forbid"`.
- After ADR-0030 lands, moving `l7_gateway/` into `crates/net/penumbra_net` requires only replacing `crate::capability` / `crate::core_types` imports with `penumbra_capability` / `penumbra_core`.
- The pure proto3 parser intentionally covers the common service/message/enum/map/oneof subset; cross-file `import` resolution, proto2 extensions, and gRPC server reflection are deferred to follow-up work.
- Upstream forwarding uses `tokio::net::TcpStream` until Milestone 5 swaps the transport layer for the user-space `smoltcp`/`quinn` stack.
