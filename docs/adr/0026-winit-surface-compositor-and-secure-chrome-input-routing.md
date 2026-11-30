# ADR-0026: `winit` surface presentation and modal `Secure Chrome` input routing

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** `mini_app.rs`, `gpu_compositor.rs`, `main.rs`, `architecture_docs_part3.md` §9, ADR-0002, ADR-0013, ADR-0017, ADR-0023

## Context

`GpuCompositor` (ADR-0023) renders the three compositor layers (Layer 0 Main, Layer 1 Shadow Diff, Layer 2 `Secure Chrome`) offscreen, but Milestone 2 requires an interactive windowed mini-app demonstrating live `Main` clicks, AI preview hatching, concurrent auto-rebase, and `Secure Chrome` click approval under `unsafe_code = "forbid"`. It also requires ensuring that `Secure Chrome` modal exclusivity blocks click-throughs into Layer 0 or Layer 1 while approval is pending.

## Decision

- Add `winit = "0.30"` and wrap window handles in `Arc<Window>` passed to `wgpu::Instance::create_surface`, keeping surface setup 100% Safe Rust (`unsafe_code = "forbid"`).
- Extend `GpuCompositor` with shared pipeline initialization (`from_adapter_and_format`) and `new_for_surface` / `configure_surface` / `present_from_read_view` so windowed surface rendering and headless readback share the same `DirtyFrameTracker`, `RetainedLayoutEngine`, `SceneIrBuilder`, and single-draw-call WGSL pass.
- Build the multi-threaded Tokio `Runtime` in a synchronous `main()` and run `winit`'s `EventLoop` on the main thread (invoked via `--mini-app` or `task mini-app`), driving 120Hz `ControlFlow::WaitUntil` redraws only when `check_needs_render` detects dirty state or resize.
- Extract pure pointer hit-test routing into `route_pointer_click`: when `Snapshot::has_pending_approval()` is true, only Layer 2 `kernel:btn_approve` / `kernel:btn_reject` clicks dispatch approval/rejection, while any Layer 0, Layer 1, or background click returns `BlockedBySecureChrome`.
- Alternatives rejected:
  - Raw window handle wrappers using `unsafe`: violates ADR-0013 (`unsafe_code = "forbid"`).
  - Running `winit` inside `#[tokio::main]`: violates OS main-thread windowing constraints and causes nested `block_on` panics.
  - Allowing background Layer 0 clicks during pending `Secure Chrome` approval: weakens the Human-in-the-Loop focus guarantee (ADR-0002).

## Consequences

- `cargo run -p os_core_runtime -- --mini-app` (`task mini-app`) launches a live interactive 3-layer compositor window on platforms with a display server.
- Pure input routing (`route_pointer_click`) runs under Miri, and the full click-to-approval lifecycle runs in headless `wgpu` integration tests without requiring a display server in CI.
- Live surface swapchain behavior depends on platform GPU drivers outside headless CI; `ControlFlow::WaitUntil` at 8.3ms performs lightweight lock-free `ArcSwap` dirty checks when idle.
