# ADR-0017: `wgpu` three-layer instanced compositor

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** `architecture_docs_part3.md` §9, `architecture_docs_part4.md` Milestone 2–3, ADR-0011, ADR-0019, ADR-0023, ADR-0026

## Context

Humans need to see the confirmed UI, the agent's preview diff, and the approval gate at the same time. Rendering must be portable (Vulkan, Metal, DX12, headless), and AI-driven UI spoofing must be impossible.

## Decision

We adopt the following compositor design. Implementation status: the layout stage is ADR-0011, the Scene IR stage is ADR-0019, the headless `wgpu` HAL with the WGSL shader and dirty-frame tracking is ADR-0023, and live `winit` window presentation with `Secure Chrome` input routing is ADR-0026. The legacy-app fallbacks are not yet implemented.

- `wgpu` as the graphics HAL, fed by Taffy layout and a flattened Scene IR (screen coordinates → NDC, bucketed by Z layer).
- A single instanced draw call composites three layers. Layer 0 is the confirmed `Main` UI. Layer 1 is the shadow diff, drawn as translucent hatching by a WGSL shader. Layer 2 is `Secure Chrome`, which the compositor itself always appends last and which applications cannot cover.
- Dirty-rect rendering at 120 Hz, driven by `ArcSwap` snapshot changes (ADR-0003).
- Legacy GUI apps are supported by fallback, in order of preference: native semantic apps, then accessibility-tree bridges (AT-SPI / UI Automation), then a VLM restricted to capability-scoped window textures.

## Consequences

- One consistent visual language for agent changes and approvals across platforms.
- Spoofing resistance depends on the compositor owning Layer 2 and input routing, which becomes complete only as PID 1 (Milestone 3).
- Shader, instancing, buffer-encoding and presentation details are recorded in ADR-0019, ADR-0023 and ADR-0026. The remaining work, legacy-app fallbacks, is tracked in `TODO.md` and needs its own ADR when the approach is chosen.
