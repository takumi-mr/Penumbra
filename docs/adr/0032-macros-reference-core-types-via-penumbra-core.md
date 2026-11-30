# ADR-0032: Procedural macros reference core types via `::penumbra_core`

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0006, ADR-0024 (amends its `runtime` argument), ADR-0030

## Context

The two macros in `os_ui_macros` emit paths to the core types in different ways:

- `define_dual_actions!` hardcodes `crate::core_types::McpToolSpec` and `crate::core_types::ViewNodeIr`. It only compiles inside a crate that has a `core_types` module, which in practice means inside `os_core_runtime`.
- `#[ui_component]` uses a single `runtime = <path>` argument (ADR-0024, default `crate`) for two different things:
  - the pure core types `core_types::McpToolSpec`, `core_types::ViewNodeIr` and `capability::SideEffectLevel`;
  - the rayon-based helpers `workers::parallel_compute_*`.

ADR-0030 moved the core types into `penumbra_core`, while the parallel helpers stay in the runtime because rayon is forbidden in the core. One path can no longer point at both.

## Decision

- **Core types use their own path.** Both macros now emit core types through a path that defaults to `::penumbra_core`, using that crate's root re-exports (`McpToolSpec`, `ViewNodeIr`, `SideEffectLevel`). `penumbra_core` now re-exports `SideEffectLevel` from `penumbra_capability` for this.
- **The path can be overridden,** as serde does with `crate = "..."`:
  - `#[ui_component(core = <path>)]`
  - `define_dual_actions! { core: <path>, ... }`
  - Any path that exposes those three items works, for example `os_core_runtime` or a future facade crate.
- **`runtime` is narrowed.** It now only locates `workers::parallel_compute_*`. Its default stays `crate`. It moves to `penumbra_store` when that crate is extracted.

Rejected alternatives:

- **Keep emitting `crate::…`:** the macros would stay unusable outside one crate.
- **Hardcode `::penumbra_core` with no override:** renamed dependencies and facade crates could not use the macros.
- **Find the crate name with `proc-macro-crate`:** it adds a dependency and reads `Cargo.toml` at expansion time. An explicit override is simpler and more predictable.

## Consequences

- Any crate can now use either macro, as long as it depends on `penumbra_core`, or names another path with `core`.
- **Breaking change for callers.** A crate that expands the macros must list `penumbra_core` as a direct dependency, or pass `core = …`. Passing `runtime = os_core_runtime` alone no longer redirects the core types.
- The guard expression is still expanded from a single AST into both projections, so the Dual Projection invariant (ADR-0006) is unchanged.
