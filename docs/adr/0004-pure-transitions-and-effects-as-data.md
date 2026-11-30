# ADR-0004: Pure transitions; side effects returned as data

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** `architecture_docs_part2.md` §5.1, `core_types.rs` (`StateDomain`), `AGENTS.md` §0.2

## Context

Branch replay (ADR-0005), approval gating (ADR-0002) and future distributed sync (ADR-0016) all require that applying the same actions to the same state always gives the same result. This only works if state transitions are free of I/O, time and randomness.

## Decision

We will build each domain on the `StateDomain` trait, which has four primitives.

- `State`: immutable and built on persistent data structures, so it can be cloned in O(1) (ADR-0015).
- `Computed`: derived from `State` by pure functions.
- `Transition`: a pure, deterministic `transition(state, action) -> TransitionOutput`. It does no async work, no I/O, and reads neither time nor random numbers.
- `Effect`: side effects are returned as data in `TransitionOutput::pending_effect`. They run only after approval, on a tokio worker pool, with a `CancellationToken`. Results come back to the store as `InternalEffectCompleted` and are applied by the pure `apply_effect_result`.

## Consequences

- Transitions can be replayed for rebase, approval-time TOCTOU re-checks and sync.
- Pure logic can be tested deterministically under Miri.
- Running effects can be cancelled immediately (`cancel_effect`). Shutdown cancels every running effect.
- Domain authors must model I/O as effects explicitly, which takes more upfront design than imperative code.
