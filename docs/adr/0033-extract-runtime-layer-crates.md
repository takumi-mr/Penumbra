# ADR-0033: Extract the runtime-layer crates and enforce their layering

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0030 (step 3 of its plan), ADR-0007, ADR-0010, ADR-0025, ADR-0028, ADR-0031

## Context

ADR-0030 split out the pure core and planned to extract the runtime layer next. Before this change, `os_core_runtime` still contained four separate kinds of code: the store, the VFS domain, the Wasm sandbox and the MCP router. Doing the extraction requires four decisions that ADR-0030 left open:

- where the new crates live;
- what stays behind in `os_core_runtime`;
- where the WIT contract moves;
- whether CI should also check the runtime-layer boundaries.

## Decision

- **Crate placement.** Each crate goes under a directory named after its layer:

  | Crate | Location | Contents |
  | :-- | :-- | :-- |
  | `penumbra_store` | `crates/runtime/` | `OsCoreStore`, `StoreHandle`, `Envelope`, `EffectExecutor`, `workers` |
  | `penumbra_vfs` | `crates/domains/` | `VfsDomain` and its disk effects |
  | `penumbra_wasm` | `crates/sandbox/` | modules `sandbox` and `component`, plus `wit/penumbra-os.wit` (moved from `crates/os_core_runtime/wit/`) |
  | `penumbra_mcp` | `crates/mcp/` | the JSON-RPC MCP router |

  `crates/core/` stays reserved for crates that pass the purity rules.
- **Dependency direction.** `penumbra_store` depends only on the core crates. `penumbra_vfs`, `penumbra_wasm` and `penumbra_mcp` depend on the store and must not depend on each other.
- **Out of scope for this step.** `approval_console` (ADR-0010) and `l7_gateway` (ADR-0031) stay in `os_core_runtime`.
  - The approval console is a front end, not MCP, so it should not go into `penumbra_mcp`.
  - The L7 gateway belongs in a future `penumbra_net` crate together with M4 sync.
  - Both moves are tracked in `TODO.md`.
- **Facade.** `os_core_runtime` keeps re-exporting the extracted crates under their old module paths (`store`, `workers`, `vfs`, `wasm_sandbox`, `wasm_component`, `mcp_router`). Existing tests and binaries therefore compile unchanged.
- **Unused dependencies.** `os_core_runtime` drops rayon, diffy, hmac and sha2. arc-swap and wasmtime are now dev-dependencies only.
- **Wider CI check.** `.github/scripts/check-core-purity.sh` now checks layering in general, keeping its name and the `task core-purity` entry point that ADR-0030 refers to. In addition to the core purity rules, it fails when:
  - a runtime-layer crate depends on wgpu, winit, taffy, hyper, rustls, tracing-subscriber or `os_core_runtime`;
  - `penumbra_store` depends on wasmtime or on any crate above it;
  - one of `penumbra_vfs`, `penumbra_wasm` or `penumbra_mcp` depends on another.

Rejected alternatives:

- **Extract one crate per PR:** these are mechanical moves with no behaviour change. Four PRs would have repeated the same facade and manifest edits four times.
- **Rename the script to `check-crate-layering.sh`:** it would break the entry point named in the accepted ADR-0030.

## Consequences

- Editing the MCP router or the VFS no longer recompiles wasmtime or wgpu, and each crate can be tested on its own.
- Sibling and upward dependencies fail in CI instead of slipping in through review.
- The `Related` line of ADR-0025 still names the old WIT path, `crates/os_core_runtime/wit/`. This ADR records the new path instead of amending ADR-0025.
- **Integration tests still live in `os_core_runtime/tests`.** Moving them next to their crates is part of the later `refactor/miri-and-tests` step.
- **More crates make the Windows Miri argfile problem from ADR-0030 worse.** Until that step lands, run Miri with a short `CARGO_TARGET_DIR`.
