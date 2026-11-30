# ADR-0016: Edge–cloud sync over QUIC/gRPC and a Semantic L7 gateway

- **Status:** Proposed
- **Date:** 2026-11-30
- **Related:** `architecture_docs_part3.md` §10, `architecture_docs_part4.md` Milestone 4, `core_types.rs` (`HlcTimestamp`)

## Context

Heavy computation and LLM inference may need to run in the cloud, while approvals must remain anchored to the user's device. Raw L4 sockets give no per-method capability enforcement. Synchronizing full state is too expensive for mobile links.

## Decision

Proposed design, not yet implemented apart from `HlcTimestamp`:

- **Sync:** edge and cloud nodes exchange HLC-stamped `ActionDelta` logs and Merkle hashes of persistent state over gRPC bidirectional streams (`tonic`) on QUIC (`quinn`). Separate streams carry human and approval commands (0), shadow diffs (1) and bulk data (2), to avoid head-of-line blocking. QUIC connection migration covers network switches.
- **Offload:** offloaded work carries an attenuated token (ADR-0001). Irreversible commits require a hardware-attested signature from the device (TPM or Secure Enclave).
- **Networking:** a user-space TCP/QUIC stack (`smoltcp`/`quinn`) feeds a Semantic L7 gateway. The gateway terminates TLS and enforces capabilities per RPC method and argument limit, and generates MCP tool schemas from `.proto` files.

## Consequences

- Deterministic transitions (ADR-0004) make log-based sync possible.
- Cross-node verification may require public-key tokens instead of HMAC (ADR-0001).
- A substantial new attack surface. A follow-up ADR is required before implementation starts.
