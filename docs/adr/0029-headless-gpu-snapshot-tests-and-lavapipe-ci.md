# ADR-0029: Coarse-grid frame snapshot verification and headless lavapipe CI

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** `frame_snapshot.rs`, `gpu_compositor.rs`, `core_integration.rs`, `miri_core.rs`, `.github/workflows/ci.yml`, ADR-0013, ADR-0014, ADR-0017, ADR-0023, ADR-0026

## Context

`GpuCompositor` (ADR-0023, ADR-0026) renders the 3-layer desktop (Main UI, Shadow Diff, and `Secure Chrome`) into an offscreen RGBA8 texture. To prevent visual regressions across compositor, shader, and layout changes, automated tests must verify rendered frame contents.

However, exact pixel-for-pixel comparison (or cryptographic pixel hashing) fails across diverse environments (hardware GPUs on Windows/macOS vs software rasterizers on Linux CI) due to 1-pixel rasterization boundaries, sub-pixel rounding, and hatching pattern phase offsets. Furthermore, default GitHub Actions `ubuntu-latest` runners lack physical GPUs, causing `wgpu::Instance::request_adapter` to fail unless a software Vulkan driver is available.

## Decision

- Implement coarse-grid frame snapshot verification in `frame_snapshot.rs` without external image crates or `unsafe` (`unsafe_code = "forbid"`):
  - Partition the RGBA8 frame into a configurable `grid_cols x grid_rows` grid (e.g. 8x6) and calculate the arithmetic average RGBA color of each cell.
  - Serialize to and parse from a diff-friendly LF-delimited plain-text format:
    ```text
    # penumbra frame snapshot v1
    source <width>x<height>
    grid <cols>x<rows>
    <RRGGBBAA> <RRGGBBAA> ...
    ```
  - Define `SnapshotTolerance` with configurable `per_channel` delta (default 24), `max_mismatched_cells` (default 4), and `hard_limit` (default 64). Minor rasterizer antialiasing variations pass, while structural changes (missing layers, altered layouts, color regressions, or Secure Chrome activation) reliably fail comparison.
- Test snapshot grid averaging, hex serialization, parsing, error recovery, and tolerance evaluation under Miri in `miri_core.rs` (`unsafe_code = "forbid"`).
- Add `wgpu_headless_compositor_frame_snapshot_regression_test` in `core_integration.rs`:
  - Renders Frame 0 (initial Main UI) and asserts self-comparison and roundtrip parsing.
  - Renders Frame 1 (AI Shadow Draft) and verifies visual divergence in draft regions.
  - Renders Frame 2 (`Secure Chrome` activation) and verifies that perimeter red border cells and modal approval dialog exceed `hard_limit`, failing comparison against the baseline.
  - Asserts that intentional snapshot corruptions fail diff checks and produce readable diagnostic summaries.
- Install software Vulkan driver (`libvulkan1`, `mesa-vulkan-drivers`, `vulkan-tools` for Mesa lavapipe) in GitHub Actions CI `Test & Build` job on Ubuntu runners, enabling headless `wgpu` compositor tests to run during PR status checks.
- Alternatives rejected:
  - Binary PNG snapshots with image decoding crates: adds unnecessary crate dependencies and opaque binary blobs in git history.
  - Strict pixel hashing (SHA-256): brittle across GPU hardware backends, causing spurious test failures on different driver versions.
  - Skipping GPU compositor tests in CI: leaves rendering pipeline, shader logic, and Secure Chrome perimeter generation unverified in pull requests.

## Consequences

- Compositor visual regression tests run headlessly in CI without requiring physical GPUs.
- Visual differences are reported with precise cell coordinates and channel deltas in standard test output.
- Text snapshots can be committed or compared in pull request reviews as standard git text diffs.
