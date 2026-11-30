# ADR-0023: Headless wgpu three-layer compositor and WGSL hatching shader

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** PR #9, `gpu_compositor.rs`, `compositor.wgsl`, `architecture_docs_part3.md` §9, ADR-0013, ADR-0017, ADR-0019

## Context

`SceneIrBuilder` (ADR-0019) outputs 48-byte `QuadInstance` arrays bucketed across Layer 0 (Main), Layer 1 (Shadow Diff), and Layer 2 (`Secure Chrome`). We need a portable, 100% Safe Rust (`unsafe_code = "forbid"`) GPU compositor stage that renders all three layers in one instanced draw call and runs in headless CI environments without a windowing server.

## Decision

- Use `wgpu = "24"` as the graphics HAL; request a high-performance hardware adapter first and fall back to `force_fallback_adapter: true` when unavailable.
- Render all three layers in a single instanced draw call (`draw(0..6, 0..instance_count)`) fed by the safe 48-byte `QuadInstance` vertex buffer (no `bytemuck`, per ADR-0013 and ADR-0019) and a 16-byte viewport uniform buffer (`encode_viewport_uniform`).
- Implement `compositor.wgsl` to render Layer 0 solid quads, Layer 1 translucent 45-degree diagonal hatching (`QUAD_FLAG_HATCH_PATTERN`), and Layer 2 kernel-owned `Secure Chrome` warning frames (`QUAD_FLAG_SECURE_FRAME`).
- Separate pure dirty-frame tracking (`DirtyFrameTracker`, tracking `Revision`, `ShadowBranch` fingerprint, and viewport size) from GPU resources so dirty-skip logic is verified under Miri.
- Alternatives rejected:
  - `bytemuck` zero-copy buffer casting: violates `unsafe_code = "forbid"`.
  - Separate render passes per layer: adds pipeline switches and breaks the single-draw-call design.
  - Requiring a native window surface in tests: blocks headless CI execution.

## Consequences

- Implements the `wgpu` HAL and WGSL shader stages of ADR-0017 with headless RGBA8 readback regression testing.
- Live window presentation (`winit`) and legacy accessibility fallbacks remain open under ADR-0017.
