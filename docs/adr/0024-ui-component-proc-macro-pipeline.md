# ADR-0024: `#[ui_component]` 4-stage procedural macro pipeline with Computed DAG and Dual Projection

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** `crates/os_ui_macros/`, `architecture_docs_part2.md` §5.2, ADR-0006, ADR-0011, ADR-0013, ADR-0019

## Context

`define_dual_actions!` (ADR-0006) covers action guards, but `architecture_docs_part2.md` §5.2 calls for `#[ui_component]` as a unified procedural macro pipeline that also compiles derived `#[computed]` dependency graphs, rejects cycles at compile time, enforces `Secure Chrome` namespace rules, and projects scene trees compatible with `RetainedLayoutEngine` and `SceneIrBuilder`.

## Decision

- Implement `#[ui_component(domain = "...", runtime = ...)]` as a module attribute macro split into `parser`, `analyze`, `codegen_state`, `codegen_mcp`, and `codegen_wgpu` while keeping `define_dual_actions!` intact.
- Use Rust module syntax (`#[state]`, `#[computed]` / `#[computed(deps(...))]`, `#[actions]` with `#[action(...)]`) and require an explicit `-> ReturnType` plus `1 + deps.len()` typed parameters so dependency signatures are validated at compile time.
- Topologically group `#[computed]` nodes into parallelizable levels (`COMPUTED_DAG_LEVELS`) using Kahn's algorithm, rejecting self-cycles and multi-node cycles at macro expansion time.
- Emit `evaluate_computed` via balanced recursive binary/ternary splits over `workers::parallel_compute_2` / `parallel_compute_3`, preserving Rayon parallelism on native targets and deterministic sequential evaluation under Miri.
- Expand the exact `guard` `syn::Expr` AST across `check_guard`, `project_mcp_tools`, `project_action_buttons`, and `project_view_tree` (layer-scoped IDs `btn:*` / `shadow:btn:*`), and reject `kernel:` in domain or MCP tool names at compile time (enforcing ADR-0019).
- Provide an optional `runtime = <path>` argument (defaulting to `crate`) so external crates and integration tests can expand `#[ui_component]` without hardcoding `crate::`.
- Alternatives rejected:
  - Custom non-Rust DSL syntax inside a function-like macro: breaks `rustfmt`, IDE syntax highlighting, and rust-analyzer navigation.
  - Implicit AST identifier scraping for `#[computed]` dependencies: fragile across local bindings and method calls compared with explicit, parameter-checked `deps(...)`.
  - Adding `trybuild` immediately for compile-fail tests: deferred because keeping `parser` and `analyze` pure `proc_macro2` + `syn` lets `cargo test` and Miri cover cycle, signature, and spoof rejections directly with zero extra dependencies.

## Consequences

- Domains can declare `State`, hierarchical `Computed` DAGs, `Action`s, MCP schemas, and `ViewNodeIr` trees from one source of truth with compile-time cycle and `kernel:` namespace checks.
- Macro diagnostics for bad signatures or cycles run inside unit-tested pure Rust before `quote!` codegen.
- Downstream crates using `#[ui_component]` pass `runtime = os_core_runtime` (or `crate` inside `os_core_runtime` itself).
