# ADR-0015: Replace `im` with `imbl` for persistent data structures

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** PR #4, PR #7, ADR-0004, ADR-0005, ADR-0013

## Context

`State` and `Snapshot::shadow_branches` rely on persistent collections for O(1) forks. The original choice, `im` 15.1, depends on `sized-chunks` 0.6.5. While adding coverage in PR #4, Miri reported a Stacked Borrows violation in `Chunk::insert` → `force_copy` whenever an `OrdMap` shifts existing entries. Production code exercises this path. `im` is no longer actively maintained.

## Decision

We will use `imbl` 7.0.2 (with the `serde` feature), the maintained fork of `im`, in place of `im`.

- The `OrdMap` and `Vector` APIs are the same, so the migration is a path rename (`im::` → `imbl::`).
- `imbl` uses `imbl-sized-chunks` 0.2, which passes Miri on the same workloads.
- The Miri regression test `miri_persistent_collections_shift_split_and_structural_sharing` covers middle inserts, node splits, removals and copy-on-write forks. It fails when built against `im` 15.1.
- The temporary Miri ignore added in PR #4 was removed.

Alternatives rejected: `rpds` (different API and serde support, larger migration), and keeping `im` with the test ignored under Miri (leaves known UB in production paths).

## Consequences

- No known undefined behaviour in the state layer.
- Minimum Rust version for this dependency is 1.85, which is compatible with edition 2024.
- `architecture_docs_part4.md` §11.2 still lists `im`. It should be updated to `imbl`. (Part 2 §5.1 was updated in PR #7.)
