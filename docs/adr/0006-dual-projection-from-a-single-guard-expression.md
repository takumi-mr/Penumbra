# ADR-0006: Dual Projection generated from a single guard expression

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** `architecture_docs_part2.md` §5.2, `os_ui_macros`, `demo_domain.rs`, `AGENTS.md` §0.3

## Context

Humans see the UI (pixel projection) and agents see MCP tools (semantic projection). If the condition that enables a button is maintained separately from the condition that exposes the matching tool, the two drift apart, and agents would need to scrape the GUI.

## Decision

We will generate both projections at compile time from one declaration.

- The procedural macro `os_ui_macros::define_dual_actions!` takes, per action, a tool name, a label, a side-effect level, a JSON schema and a `guard` expression. From these it generates `check_guard`, `project_mcp_tools` (`McpToolSpec::guard_passed`) and `project_action_buttons` (`ViewNodeIr::enabled`), all expanded from the **same `syn::Expr`**.
- The design document's `#[ui_component]` attribute DSL is the long-term target. The current function-like macro implements its Parse and Codegen passes for actions.
- Generated node IDs are unique per layer (`btn:…`, `shadow:btn:…`), which became necessary once the retained layout engine (ADR-0011, #6) arrived.

## Consequences

- UI and MCP availability cannot diverge, and a test asserts their equivalence.
- Domains express their guards once.
- Macro error paths run at compile time, so testing them requires `trybuild`, which is not yet adopted.
- The remaining `#[ui_component]` work (Computed DAG analysis, wgpu scene codegen) is still open.
