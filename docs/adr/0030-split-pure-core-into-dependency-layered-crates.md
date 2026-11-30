# ADR-0030: Split the pure core into dependency-layered crates

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0001, ADR-0004, ADR-0012, ADR-0013, `architecture_docs_part4.md` §11.1, `AGENTS.md` §0.2

## Context

All runtime code lives in one crate, `os_core_runtime` (about 8,300 lines in 22 modules). It holds the pure core (capabilities, `StateDomain`, runtime model, risk policy) together with tokio, wasmtime, taffy, wgpu/winit, the MCP router, the demo domain and the binary. This causes three problems:

- **Invariant §0-2 is not enforced by the compiler.** The supposedly pure types already depend on tokio. `StateDomain::execute_effect` takes a `tokio_util::CancellationToken`, and `runtime_model` holds `tokio::sync::oneshot` senders in `Envelope`.
- **Builds are coupled.** Every change rebuilds everything, and the Miri job builds wasmtime and wgpu just to check pure logic.
- **The roadmap needs separate crates.** M3 (Linux-only DRM/KMS and seccomp), M4 (quinn/tonic) and M5 (HAL, eventually `no_std`) cannot share one crate cleanly (ADR-0012).

## Decision

We will split the workspace into crates layered by heavy dependencies, not by module count. Dependencies only point downwards:

```
penumbra_capability  ←  penumbra_core  ←  store / vfs / wasm / mcp  ←  binaries
                                       ←  scene ← compositor ← shell
```

This ADR covers the first step:

- `crates/core/penumbra_capability`: the former `capability.rs` (macaroon tokens, `SideEffectLevel`, manifests). Dependencies are hmac, sha2, hex, serde, serde_json, thiserror and uuid.
- `crates/core/penumbra_core`: the former `core_types.rs`, `risk.rs` and `runtime_model.rs`. It depends only on `penumbra_capability`, imbl, serde, serde_json, thiserror and uuid.
- **`StateDomain` is now pure.** `execute_effect` moves to a new runtime-side trait, `EffectExecutor: StateDomain`, in `os_core_runtime::store`. Only `OsCoreStore::spawn*` requires `EffectExecutor`. Code that only reads snapshots (MCP, compositor, Wasm host) still needs only `StateDomain`.
- **`Envelope` moves to `os_core_runtime::store`,** because it carries tokio reply channels.
- **The old paths keep working for now.** `os_core_runtime` re-exports `capability`, `core_types`, `risk` and `runtime_model`, so existing paths (including the `crate::core_types::…` paths emitted by `os_ui_macros`) still resolve.
- **CI enforces purity.** `.github/scripts/check-core-purity.sh` (`task core-purity`, run in the Clippy Lint job) fails if either core crate depends, directly or transitively, on tokio, tokio-util, rayon, arc-swap, wasmtime, wgpu, winit, taffy or tracing-subscriber.

Later steps, each in its own `refactor/` PR:

1. Make the macro emit `::penumbra_core::` paths.
2. Extract `penumbra_store`, `penumbra_vfs`, `penumbra_wasm` and `penumbra_mcp`.
3. Extract `penumbra_scene`, `penumbra_compositor` and `penumbra_shell`, and move the demo code to `examples/`.
4. Restrict Miri to the pure crates and consolidate the integration tests.
5. Remove the facade.

Rejected alternatives:

- **Cargo features on one crate:** features are additive and do not stop the pure modules from importing tokio.
- **A runtime-agnostic cancellation type in the core:** this would add an abstraction only one runtime uses. The cancellation type belongs with the executor.
- **One crate per module:** this produces too many manifests and public API surfaces for little isolation gain.
- **`cargo-deny` bans for the purity check:** a new tool and dependency is not needed when `cargo tree` already answers the question.

## Consequences

- Pure-core purity is now a build-time and CI guarantee instead of a review convention.
- `StateDomain` implementations that run in a store need a second `impl EffectExecutor` block. This is a breaking change for any downstream domain.
- Items shared across crates must be `pub`, so the public surface of the core crates must be curated deliberately.
- For the transition period the crate layout is mixed (`crates/core/*` next to `crates/os_core_runtime`), and two import paths exist for the same items. Removing the facade is tracked in `TODO.md`.
- Release versioning is unchanged: all crates share `workspace.package.version` under the single release-please package.
