# ADR-0039: Per-user store isolation via `TenantRegistry`

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0003 (single-writer store), ADR-0001 (OCap tokens), ADR-0005 (ShadowBranch), M4 QUIC sync

## Context

`OsCoreStore` was designed for a single operator (one human + one or more AI agents sharing the same `Main` state).
Multi-user scenarios require that each user's state, capability budget, and AI branches are fully isolated from every other user's.
The current design has no concept of a user namespace: `Origin::Human { user_id }` carries an identity string, but all human actions mutate the same `Main`.

Three isolation strategies were considered:

| Option | Description | Verdict |
| :-- | :-- | :-- |
| **Process isolation** | One OS process per user | Correct but heavy; too much overhead for a local multi-user session. |
| **Store isolation** (`TenantRegistry`) | One `OsCoreStore` per user inside a single process | Chosen: zero changes to the store itself; the registry is a thin routing layer. |
| **Shared Main + per-user ShadowBranch** | All users write to the same Main; human actions also go through ShadowBranch | Requires changing `handle_human_action`; makes the approval semantics ambiguous (who approves whose Human actions?). |

The decision is to build `TenantRegistry<D>` inside `penumbra_store` as an optional multiplexing layer that maps a `user_id: &str` to a `StoreHandle<D>`.

## Decision

We will add `TenantRegistry<D: EffectExecutor>` to `penumbra_store`:

- **Lazy creation.** `get_or_create(user_id)` returns a `StoreHandle<D>` for an existing tenant or spawns a new `OsCoreStore` for a new one.
  New stores are created with the shared `CapabilityAuthority` and a unique `node_id` derived from an atomic counter, so each user's HLC is distinct and compatible with the M4 distributed sync design.
- **Explicit removal.** `remove(user_id)` shuts down the store for that user (sends `Envelope::Shutdown`), waits for its event loop to finish, and unregisters it. `shutdown_all()` does the same for every tenant.
- **Thread-safe.** The internal map is a `tokio::sync::RwLock<HashMap<…>>` — not `DashMap`, to avoid a new dependency.
- **No shared state between tenants.** `CapabilityAuthority` is shared (read-only: it only verifies tokens) but every store has its own `Main` state, `ShadowBranch` map, `token_budget_used`, and `RiskPolicy`.
- **`RiskPolicy` per tenant.** `get_or_create_with_policy` allows the caller to supply a custom `RiskPolicy`; the default variant (`get_or_create`) uses `RiskPolicy::default()`.

Rejected alternatives:
- `DashMap` as the backing store: introduces a new crate dependency without meaningful benefit given the low write frequency of tenant creation/removal.
- `Arc<Mutex<…>>`: inferior throughput when many tenants are reading concurrently; `RwLock` is strictly better.

## Consequences

**Positive**
- `OsCoreStore`, `StoreHandle`, `ShadowBranch`, and all existing tests are unchanged.
- Each user's HLC `node_id` is unique → M4 `ActionDelta` Merkle sync can identify per-user origins without ambiguity.
- A single `CapabilityAuthority` issues tokens scoped per user via `BoundSubject` Caveat; no second authority needed.
- `TenantRegistry` itself is small (< 150 lines) and covered by integration tests in `penumbra_store/tests/`. They need a tokio runtime, so they are ignored under Miri; the registry adds no new pure logic that Miri would need to check.

**Negative / follow-up**
- Cross-tenant shared resources (a file visible to multiple users) are out of scope and must be handled at the domain level (e.g. a dedicated "system" tenant whose `StoreHandle` is passed to domain logic as a read-only view).
- `node_id` is a `u32`; a process can host at most ~4 billion tenants before wrapping (not a practical limit).
- Approval consoles and MCP routers must be instantiated per tenant; callers are responsible for routing the right `StoreHandle` to the right user session.
