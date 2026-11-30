# ADR-0034: Two-tier Miri scope and test colocation

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0013, ADR-0030, ADR-0033, `AGENTS.md` §4.1, §5

## Context

`task miri` ran `cargo +nightly miri test --workspace`. On Windows this stopped with `cargo uses an argfile to invoke rustc, which is not supported by cargo-miri`. Recent nightly cargo passes one `-L` flag per dependency, and any test binary that links `os_core_runtime` pulls in wgpu, wasmtime and hyper. Those commands passed about 28.6K characters on `main` before the L7 gateway and about 35K after it, above the roughly 32K limit on Windows. A short `CARGO_TARGET_DIR` no longer helps. Linux CI is not affected.

The cause is where the tests live, not Miri itself. Most Miri-checked tests exercise only the pure core, but they were built into `os_core_runtime`, the crate that links everything. Each integration test file was also its own binary, so the heavy dependencies were linked many times.

## Decision

- **Reference domain crate.** `demo_domain.rs` becomes `penumbra_demo` (`crates/domains/`). Its only heavy dependency is tokio, so it can be built under Miri. `os_core_runtime` still re-exports it as `demo_domain`.
- **Colocate pure tests with the crate they test:**
  - `penumbra_capability`: `miri_capability`
  - `penumbra_core`: `miri_core_pure` (HLC, risk evaluator, persistent collections)
  - `penumbra_demo`: `pure_core_edge_cases`, `miri_pure_transition`
  - `penumbra_vfs`: `vfs_pure`, `vfs_runtime`
  - `penumbra_wasm`: `wasm_component`
- **Single cross-crate test binary.** Tests that need several crates stay in `os_core_runtime`, merged into one binary, `tests/it/main.rs`. These are the store, MCP, Wasm, compositor and L7 gateway integration tests, plus the UI Miri tests.
- **Two Miri tiers:**
  - `task miri` runs `penumbra_capability`, `penumbra_core`, `penumbra_vfs`, `penumbra_demo` and `os_ui_macros`. It works on every platform.
  - `task miri-full` runs `--workspace`, exactly like CI. It is limited to Linux and macOS with `platforms:` in the Taskfile.
  - `task verify` runs both, so on Windows the full run is skipped and left to CI.
- **No CI change.** The `Miri UB Check` job still runs `cargo +nightly miri test --workspace`, so required status check names are unchanged.
- **Layering check.** `check-core-purity.sh` covers `penumbra_demo` too. It must not depend on the other runtime-layer crates, and they must not depend on it.

Rejected alternatives:

- **Rely on unstable nightly cargo options to shorten the command line:** the behaviour can change between nightlies.
- **Drop Miri locally and rely on CI only:** this loses the fast feedback for the pure logic that Miri protects (ADR-0013).
- **Skip heavy tests with `cfg(miri)`:** the problem is the size of the compile command, which `cfg` does not reduce.
- **Put `WorkspaceDomain` in `penumbra_store`:** this would add domain code and test-only types to the runtime core.

## Consequences

- Windows developers can run `task miri` again, with the same Miri coverage as before for capabilities, risk, HLC, state transitions, the VFS and the macros.
- **Some Miri tests are checked only by `task miri-full` and CI.** These are layout, scene IR, the compositor dirty tracker, mini-app routing, frame snapshots, the approval console parser and the pure L7 gateway tests. They move into lighter crates when `penumbra_scene` / `penumbra_compositor` / `penumbra_net` are extracted (see `TODO.md`).
- `miri-full` still fails on Windows if run by hand. Use CI or Linux/WSL.
- The test count is unchanged (94). Only the location moved, so the same tests run in fewer, smaller binaries.
- Test helper names are now module-scoped inside `tests/it/`. Adding a new cross-crate test file means adding one `mod` line to `tests/it/main.rs`.
