# ADR-0038: Run Miri as one tier on every crate except `penumbrad`

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0013, ADR-0034 (replaces its two-tier Miri decision only), ADR-0037, `AGENTS.md` §4.1, §5

## Context

ADR-0034 split Miri into `task miri` (a list of light crates, works on Windows) and `task miri-full` (`--workspace`, the same command as CI, Linux and macOS only). At that time some Miri tests still lived in the crate that links everything, so the two tiers ran different tests.

After ADR-0036 and ADR-0037 that is no longer true:

- Every test that Miri executes lives in a library crate. The only crate with tests outside that set is `bins/penumbrad`, and all 28 of its tests are ignored under Miri (`#[cfg_attr(miri, ignore = "...")]`), because they need tokio sockets, a GPU or Cranelift.
- `cargo +nightly miri test --workspace --exclude penumbrad` runs on Windows with the default target dir. It executes the same tests as the list in `task miri` (59 passed, 0 failed, 11 ignored when checked), and the extra crates (store, mcp, wasm) contribute only ignored tests.
- The explicit crate list must be edited by hand when a crate gets Miri tests, and a forgotten crate silently loses coverage. `miri-full` exists only because of the `penumbrad` test binary, which only compiles under Miri and runs nothing.

## Decision

- **One tier.** `task miri` runs `cargo +nightly miri test --workspace --exclude penumbrad`, and the CI `Miri UB Check` job runs exactly the same command. `task miri-full` is removed, and `task verify` runs `task miri` only.
- **Why exclude `penumbrad`:** it links every crate, so its test binary exceeds the Windows command-line limit that broke `--workspace` before (ADR-0034). Because its tests are all ignored under Miri, excluding it loses nothing.
- **Guard against hidden tests.** `.github/scripts/check-miri-scope.sh` fails when a test under `bins/penumbrad/tests` is not ignored under Miri. `task miri` and the CI job run it before Miri. A test that should run under Miri belongs in a library crate's `tests/`.
- **New crates are covered automatically.** A new workspace member is included without any edit to the Taskfile or the workflow.
- **Required checks do not change.** The job name `Miri UB Check` is the same.

Rejected alternatives:

- **Keep `miri-full` for parity with CI:** it would run the same tests as `task miri` and exist only to compile a test binary where nothing runs.
- **Keep the explicit crate list and add a check that it is complete:** the exclusion list has one entry, and a forgotten crate cannot happen with it.
- **Move the `penumbrad` integration tests into a library crate so that nothing needs excluding:** they exercise the binary's crate composition, and a test-only member would link everything as well.

## Consequences

- A developer on any platform runs the same Miri command as CI.
- Adding a library crate with Miri tests needs no configuration. Adding a test without the Miri ignore attribute to `penumbrad` fails the guard.
- The guard counts attributes with a text search, so it assumes tests are written with `#[test]` or `#[tokio::test]` and the ignore with `cfg_attr(miri, ignore ...)`. A different style would need the script updated.
- The verification gate loses one task and one platform-specific branch.
