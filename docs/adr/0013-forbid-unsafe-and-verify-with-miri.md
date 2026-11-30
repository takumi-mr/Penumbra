# ADR-0013: Forbid `unsafe` code and verify core logic with Miri

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** commit `e5e95ee`, PR #4, PR #7, `Cargo.toml` `[workspace.lints]`, `AGENTS.md` §4, ADR-0015

## Context

Penumbra is a security boundary, and memory-safety bugs would undermine every capability guarantee. Third-party crates may still contain `unsafe` code, as the UB found in `sized-chunks` showed (ADR-0015).

## Decision

- `unsafe_code = "forbid"` at the workspace level, which cannot be overridden per crate. Clippy runs with `all` and `pedantic` as errors, and `unwrap`, `dbg!`, `todo!` and `unimplemented!` are banned in production code.
- Pure core logic (capabilities, transitions, diffs, Dual Projection, HLC, risk, layout, persistent collections) is tested under Miri (`task miri`, CI job "Miri UB Check").
- Tests that need tokio multi-thread runtimes, OS threads or Cranelift JIT are marked `#[cfg_attr(miri, ignore = "<reason>")]`. Pure tests live in Miri-eligible files (`miri_core.rs`, `pure_core_edge_cases.rs`). Runtime and integration tests live in separate files.
- Coverage is measured with `cargo llvm-cov` (63% → 86% lines in PR #4). The binary demo (`main.rs`) is out of scope.
- A Miri failure caused by a dependency is fixed by changing the dependency. Hiding it with an ignore is only a temporary measure that must be tracked.

## Consequences

- Undefined behaviour in our own code is ruled out at compile time, and Miri catches it in dependencies along the paths we test.
- Miri runs are slow, which constrains the size of pure tests.
- CI uses the latest stable toolchain, so new lints can fail CI even when local checks pass (as with `assert_is_empty` in PR #4).
