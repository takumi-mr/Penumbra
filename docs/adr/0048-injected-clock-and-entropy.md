# ADR-0048: Inject the clock and entropy instead of reading the OS from the pure core

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0001 (capability tokens), ADR-0016 / ADR-0044 (HLC), ADR-0041 (pattern: trait in the pure layer, implementation in the HAL), ADR-0047 (platform boundary; this is `refactor/core-clock-entropy`)

## Context

ADR-0047 lists the wall clock and OS randomness in the pure core as a transitional exception:

- `penumbra_capability` exposed `current_time_ms()` (`SystemTime::now`) and used it to stamp tokens.
- `CapabilityAuthority::new_ephemeral` built its root secret from two `Uuid::new_v4()`, so only 244 of its 256 bits were random.
- Token IDs were also `Uuid::new_v4()`.
- In `penumbra_core`, `HlcTimestamp::{new, tick, merge}` read the clock themselves, and `BranchId` and `EffectId` had `new()` and `Default` backed by OS randomness.
- Upper layers called `current_time_ms()` too (store, MCP read view, L7 gateway), and the approval console made its token from two UUIDs.

On the microkernel, these come from `TaskHal::realtime_now_ns` and `DeviceHal::fill_random`.

## Decision

- **Traits in the pure layer.** `penumbra_capability::env` defines:
  - `Clock` (`now_ms`) and `Entropy` (`fill`)
  - `Environment { clock, entropy }`
  - `random_uuid(&dyn Entropy)`, a v4 UUID built from injected bytes.

  For tests and simulation only, it also provides deterministic, OS-free implementations: `ManualClock` and `SeededEntropy` (SHA-256 in counter mode, predictable), plus `Environment::deterministic(seed, start_ms)`.
- **OS implementations in the HAL.** `penumbra_hal::env` provides `SystemClock` (`SystemTime`), `OsEntropy` (`getrandom`) and `system()`. Composition roots pass them in: `penumbrad`, the mini-app, and tests that want real time.
- **Pure functions take their inputs.**
  - `HlcTimestamp::new(node_id, now_ms)`, `tick(now_ms)` and `merge(remote, now_ms)`.
  - `BranchId::random(&dyn Entropy)` and `EffectId::random(&dyn Entropy)`. The ambient `new()` and `Default` are removed.
- **The authority carries the environment.**
  - `CapabilityAuthority::new(issuer, secret, env)` and `new_ephemeral(issuer, env)`. The latter now draws a full 256-bit secret from `env.entropy`.
  - Token issue times and IDs come from `env`. `current_time_ms()` is removed.
  - The store already receives `Arc<CapabilityAuthority>` at spawn, so it takes `authority.environment()` for its HLC, token-check time, branch and effect IDs, and approval nonces. Its spawn API and `StoreConfig` do not change.
  - The MCP read view gets the same clock, and the L7 gateway uses its authority's clock.
- **Console token.** The approval console's ephemeral token is 32 bytes from an injected `Entropy`: `generate_ephemeral_token(&dyn Entropy)`.
- **CI check.** `check-core-purity.sh` now fails if `SystemTime::now`, `Uuid::new_v4` or `getrandom::` appears in the `src/` of any crate other than the platform crates (`penumbra_hal`, `penumbra_lockdown`). Comments and tests are not checked.

Rejected alternatives:

- **A separate std-environment crate as the default.** It needs fewer test edits, but it adds a crate that overlaps the HAL's role in ADR-0047.
- **Adding a clock and entropy to `StoreConfig`.** The store already shares its root of trust with the authority. A second source could disagree with it, for example the token-issue clock against the verification clock.
- **Keeping `BranchId::new()` and `Default`.** They are ambient randomness, and they hide where IDs come from.

## Consequences

**Positive**

- The pure core no longer touches the OS for time or randomness, and CI keeps it that way.
- Pure tests run on a fixed clock and seeded entropy, so they are reproducible under Miri.
  - HLC edge cases now assert the exact injected time; previously the test could only check that time had moved forward.
  - A test checks that IDs come from the injected source: unique per draw, reproducible per seed, valid v4.
- Runtime and integration tests use `penumbra_hal::env::system()`, the same OS sources as before.
- Root secrets now have a full 256 bits of randomness.

**Negative**

- These are breaking API changes: `CapabilityAuthority::new` and `new_ephemeral`, `HlcTimestamp`, `BranchId`/`EffectId`, `McpReadView::new`, and `generate_ephemeral_token`. All call sites are updated.
- `penumbra_net`, `penumbra_wasm` and `penumbra_compositor` gain `penumbra_hal` (without default features) as a dev-dependency.
- `SeededEntropy` is predictable. It is documented as test-only, but nothing stops production code from using it.
