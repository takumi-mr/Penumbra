# ADR-0001: Object-capability security with HMAC-chained (macaroon) tokens

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** `architecture_docs_part1.md` §1–2, `capability.rs`, `AGENTS.md` §0.1

## Context

AI agents operate the system through MCP and RPC. Agent reasoning can be hijacked by prompt injection, so identity-based ambient authority (UIDs, process permissions) is not an acceptable trust boundary. Permissions also need to be delegated: from a parent agent to sub-agents, and from the device to cloud offload targets. Each delegated permission must be narrower than the one it came from, and must be created without access to the root secret.

## Decision

We will use an object-capability model in which a `CapabilityToken` is the only trust boundary for AI-initiated operations.

- A token carries a subject, allowed actions, a resource prefix, a maximum side-effect level, an expiry, and an effect budget. A human approves it up front through a declarative `CapabilityManifest`, which avoids approval fatigue.
- Tokens are signed with an HMAC-SHA256 chain in the macaroon style. `attenuate()` appends a `Caveat` and re-chains the MAC. Caveats can only narrow permissions, and any attempt to widen them is rejected with `InvalidAttenuation`.
- `CapabilityAuthority::verify` recomputes the chain and compares it in constant time. It then checks subject, expiry, action, resource scope, side-effect level and budget, in that order.
- The MCP router filters exposed tools by the active token, which also reduces LLM context usage.

Alternatives: ACL/role-based checks were rejected because they reintroduce ambient authority. Biscuit (public-key tokens) remains an option for cross-node delegation later.

## Consequences

- An injected agent cannot exceed its token's scope. The runtime rejects such calls at the boundary.
- Attenuation works offline, without the root key.
- Verification uses a symmetric secret, so only nodes that hold the authority's secret can verify tokens. Cross-node verification (Milestone 4) may require public-key tokens.
- Every `StateDomain` action must declare an `ActionMeta` (resource, side effect, cost) so that it can be checked.
