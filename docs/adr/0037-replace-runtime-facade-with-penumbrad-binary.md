# ADR-0037: Replace the `os_core_runtime` facade with the `penumbrad` binary

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0030 (last step of its plan), ADR-0033, ADR-0034, ADR-0035, ADR-0036, `architecture_docs_part4.md` §11.1

## Context

ADR-0030 introduced `os_core_runtime` as a temporary facade. Each later extraction (ADR-0033, ADR-0035, ADR-0036) re-exported the moved code under its old module path, so existing tests and the binary kept compiling. After ADR-0036 nothing was left in the crate except:

- `lib.rs`, which only re-exports other crates, and a one-line `runtime_model` shim;
- `main.rs`, the boot demo, MCP stdio server, console client and mini-app launcher;
- the cross-crate integration tests in `tests/it/`.

The facade gives two import paths for every item, hides the real crate boundaries from readers and tests, and still lets code depend on all crates at once.

## Decision

- **Remove the `os_core_runtime` crate.** Its library part is deleted. Nothing is lost, because every item already lives in one of the extracted crates.
- **Add `bins/penumbrad`,** a binary package named `penumbrad`, in a new top-level `bins/` directory. It holds the former `main.rs` and the cross-crate integration tests (`tests/it/`). Both now import from the extracted crates directly. The macro test uses `runtime = penumbra_store`.
- **Only binaries go in `bins/`.** Libraries stay under `crates/`, so a crate that is a binary is easy to tell from one that is not.
- **Default log filter.** The old default, `os_core_runtime=info`, only matches events whose target starts with `os_core_runtime`. Since ADR-0033 moved the store out, its `info` events (for example "ShadowBranch approved and committed to Main") no longer matched and were hidden. The binary now sets a default that names `penumbrad` and every first-party crate. `RUST_LOG` still overrides it.
- **Commands.** `cargo run -p os_core_runtime` becomes `cargo run -p penumbrad`. `task demo`, `task mcp`, `task interactive` and `task mini-app` are updated, and so is `AGENTS.md`. Accepted ADRs that name `os_core_runtime` are left unchanged as history.
- **Layering check.** `check-core-purity.sh` now names `penumbrad` in place of `os_core_runtime` in its forbidden lists. The binary itself has no restrictions.
- **Releases.** release-please is unaffected. It tracks one package for the whole workspace and bumps `workspace.package.version`.

Rejected alternatives:

- **Keep the facade for outside users of the old paths:** no workflow or manifest publishes these crates (no `cargo publish` step, no registry configuration), so the repository itself is the only place the old paths are known to be used.
- **Put the integration tests into a separate test-only crate:** the binary already depends on the crates the tests need, so an extra member would add a manifest with no gain.
- **Name the package `os_core_runtime` and keep it as a binary:** the name describes a library that no longer exists.

## Consequences

- Each item has one import path, and every use of a crate boundary is explicit in the importing code.
- `os_core_runtime` no longer exists. Any local script or shortcut that runs `cargo run -p os_core_runtime` must change to `-p penumbrad`.
- The default log output of the demo shows the store's `info` events again. Standard output of the demo and of `--mcp-stdio` is unchanged, since logs go to stderr.
- The crate split planned in ADR-0030 is finished. New code can be placed by following the layering rules in `check-core-purity.sh`.
