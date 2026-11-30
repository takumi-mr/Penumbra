//! Penumbra の `wgpu` コンポジタ（ADR-0017 / ADR-0023 / ADR-0029 / ADR-0035）。
//!
//! - `gpu_compositor`: 3 レイヤー Instanced 描画、Dirty-Rect 追跡、WGSL シェーダ
//! - `frame_snapshot`: 粗グリッドのフレームスナップショット回帰テスト用ユーティリティ

pub mod frame_snapshot;
pub mod gpu_compositor;

pub use frame_snapshot::{
    CellMismatch, FRAME_SNAPSHOT_HEADER, FrameSignature, SnapshotDiff, SnapshotError,
    SnapshotTolerance,
};
pub use gpu_compositor::{
    CompositorError, CompositorStats, DirtyFrameTracker, GpuCompositor, RenderedFrame,
};
