# ADR-0035: Extract the UI-layer crates

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0030 (step 4 of its plan), ADR-0011, ADR-0017, ADR-0019, ADR-0023, ADR-0026, ADR-0029, ADR-0033, ADR-0034

## Context

ADR-0030 planned to extract the UI code after the runtime layer. At this point `os_core_runtime` still held the layout engine, the Scene IR builder, the `wgpu` compositor with its shader, the frame snapshot utilities and the `winit` mini-app, next to the approval console and the L7 gateway.

- `layout_engine` and `scene_ir` need only `taffy` and the core types. They have no GPU or async dependency, so they can be checked by Miri on any platform.
- The compositor and the `winit` shell are the only users of `wgpu` and `winit`.
- ADR-0034 left six UI Miri tests that ran only in `task miri-full` and CI because they were built into the crate that links everything.

## Decision

- **Three crates under `crates/ui/`:**

  | Crate | Contents |
  | :-- | :-- |
  | `penumbra_scene` | `layout_engine` and `scene_ir`. Depends only on `penumbra_core`, `taffy`, `serde` and `thiserror`. |
  | `penumbra_compositor` | `gpu_compositor`, `compositor.wgsl` and `frame_snapshot`. Adds `wgpu`, and `penumbra_store` for `McpReadView`. |
  | `penumbra_shell` | the former `mini_app` module as the crate root. Adds `winit` and `penumbra_demo`. |

- **Dependency direction.** `penumbra_core ← penumbra_scene ← penumbra_compositor ← penumbra_shell ← os_core_runtime`.
  - `penumbra_scene` must not depend on any async, parallel, GPU, windowing, HTTP or runtime-layer crate.
  - The compositor must not depend on `winit` or the shell.
  - None of the three may depend on the wasm, vfs or mcp crates.
  - The runtime-layer crates must not depend on the UI crates.
  - `check-core-purity.sh` enforces all of this.
- **`frame_snapshot` stays an ordinary module** of `penumbra_compositor` and is not gated behind a `testing` feature, as `TODO.md` had proposed. It is small and has no extra dependencies, so a feature would only add configuration.
- **Facade.** `os_core_runtime` re-exports the crates under the old module names (`layout_engine`, `scene_ir`, `gpu_compositor`, `frame_snapshot`, `mini_app`) and drops its direct `taffy`, `wgpu` and `winit` dependencies.
- **UI Miri tests move into their crates** (layout, Scene IR with the `#[ui_component]` pipeline, compositor tracker with the WGSL contract and frame snapshots, mini-app routing). `task miri` now also covers `penumbra_scene`, `penumbra_compositor` and `penumbra_shell`. The test for the macro uses `runtime = penumbra_store`.
- **Left in `os_core_runtime`:** `main.rs`, `approval_console` and `l7_gateway` (see `TODO.md`). The planned move of the demo to `examples/` is not done. The demo is a library crate (`penumbra_demo`, ADR-0034) that tests depend on.

Rejected alternatives:

- **Move `McpReadView` into the core so the compositor does not need the store:** it is built on `arc-swap`, which the pure core must not depend on.
- **One `penumbra_ui` crate:** the scene code would then link `wgpu` again, and Miri on it would fail with the same long command line that ADR-0034 fixed.
- **Feature-gate `wgpu` inside one crate:** features are additive and would not stop the scene code from importing it.

## Consequences

- The scene pipeline can be built and tested without GPU, windowing or async dependencies.
- The Miri tests for UI crates, including the two that link `wgpu` and `winit`, run under `task miri` on Windows, because the compile command of each crate stays below the Windows limit.
- Only the approval console, the L7 gateway and one `core_integration` test (7 tests in all) are still checked by `miri-full` and CI alone.
- The UI layer sits above the runtime layer, because the compositor reads store snapshots. This is a one-way dependency, and the runtime layer cannot import the UI crates.
- Shared items must be `pub`, so the public surface of the three crates is now an API to keep stable.
- All 94 tests are unchanged in number. Only their location changed.
