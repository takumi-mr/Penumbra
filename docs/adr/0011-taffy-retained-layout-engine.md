# ADR-0011: Taffy retained layout engine with enforced Secure Chrome Z-order

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** PR #6, `layout_engine.rs`, `architecture_docs_part3.md` §9.1–9.2, ADR-0002, ADR-0006

## Context

The `ViewNodeIr` produced by Dual Projection has to be laid out for the compositor every frame. Rebuilding the layout tree every frame is wasteful. The layout layer must also guarantee that `Secure Chrome` cannot be covered and that clicks cannot pass through it.

## Decision

- We use `taffy` 0.7 inside a retained-tree `RetainedLayoutEngine`. Nodes are diffed by signature, and unchanged frames skip `compute_layout` and reuse existing nodes.
- Flexbox and absolute layout are resolved to absolute rectangles, with conversion to NDC (`LayoutRect::to_ndc`) for `wgpu`.
- Z-order is forced as Layer 0 → Layer 1 → Layer 2 (`Secure Chrome`). While `Secure Chrome` is shown, `hit_test_interactive` blocks input to the background layers.
- Duplicate node IDs are a layout error (`DuplicateNodeId`).

## Consequences

- Layout cost is proportional to what changed.
- The approval gate cannot be hidden or clicked through at the layout and hit-test level, but GPU rendering still has to honour the same ordering (ADR-0017).
- Node IDs must be globally unique, which affects macro-generated IDs (ADR-0006).
