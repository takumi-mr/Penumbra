# ADR-0003: Single-writer `OsCoreStore` with lock-free snapshot publication (CQRS)

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** `architecture_docs_part2.md` §6.1, §7, `store.rs`, `workers.rs`

## Context

Humans, MCP clients, Wasm guests and effect workers all modify state concurrently. Fine-grained locking would make ordering non-deterministic and risks deadlocks. Meanwhile, readers such as a 120 Hz compositor and parallel MCP requests need very low-latency reads.

## Decision

We will separate writes from reads.

- **Writes:** every input is normalized into a typed `Envelope` and sent over a single MPSC channel to one `OsCoreStore` event loop per domain. That loop alone runs transitions, rebases, approvals and effect completions, in a deterministic order.
- **Reads:** after each change the store publishes an immutable `Arc<Snapshot>` through `ArcSwap`. `McpReadView` gives readers lock-free, zero-copy access.
- Independent `Computed` nodes are evaluated in parallel with `rayon` (`parallel_compute_*`). Under Miri this falls back to sequential evaluation.
- Independent apps and services each get their own store. Cross-domain operations are coordinated by the router (Saga pattern, future work).

## Consequences

- No lock contention or deadlocks on state. Behaviour is deterministic and easy to test.
- Reads never block writes, and readers can see a snapshot that is slightly stale. That is acceptable for UI and MCP reads.
- Per-domain write throughput is limited by a single loop, so transitions must stay cheap.
- `clippy::await_holding_lock = "deny"` backs up the "no locks across await" rule.
