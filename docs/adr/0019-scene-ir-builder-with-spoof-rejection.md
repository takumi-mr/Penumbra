# ADR-0019: Scene IR builder with Secure Chrome spoof rejection and safe instance encoding

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** PR #8, `scene_ir.rs`, `architecture_docs_part3.md` §9.1–9.2, ADR-0011, ADR-0013, ADR-0017

## Context

Laid-out nodes from the retained layout engine (ADR-0011) must be flattened into GPU-ready instances for the three-layer compositor (ADR-0017). Two problems need solving. First, a node produced by an application or agent must never be able to present itself as kernel `Secure Chrome`. Second, the design document assumes `bytemuck` for zero-copy buffer upload, but `bytemuck`'s casting relies on `unsafe` traits, which conflicts with `unsafe_code = "forbid"` (ADR-0013).

## Decision

- `SceneIrBuilder::build_frame` converts `ComputedNodeRect`s into a `SceneFrame` of `QuadInstance`s, bucketed into Layer 0 (Main), Layer 1 (Shadow Diff) and Layer 2 (Secure Chrome).
- Buttons whose enabled state differs between `Main` and the `ShadowBranch` get a translucent hatch overlay (`QUAD_FLAG_HATCH_PATTERN`) drawn at the `Main` coordinates.
- **Spoof rejection:** any node that claims `layer_tag >= 2` without the reserved `kernel:` ID prefix is rejected with `SceneError::SpoofedSecureChrome`.
- While approval is pending, the builder always appends the Secure Chrome scrim and a four-edge warning frame (`QUAD_FLAG_SECURE_FRAME`) at the end of the instance array, so they are drawn on top.
- **No `bytemuck`:** a fixed 48-byte `QuadInstance::to_bytes` and `encode_instances_bytes` serialize instances explicitly in safe Rust.

## Consequences

- The Scene IR stage of ADR-0017 is implemented and Miri-tested. The `wgpu` HAL, shaders and render loop remain open.
- The `kernel:` prefix becomes a reserved namespace. Domain and macro-generated IDs must never use it.
- Explicit encoding costs one copy per frame compared with zero-copy casting. This is acceptable at the current scale and can be revisited only through a new ADR, because it trades away the `unsafe` ban.
- `architecture_docs_part4.md` §11.2 still lists `bytemuck`. It should be updated.
