//! Penumbra のシーンパイプライン（GPU 非依存、ADR-0011 / ADR-0019 / ADR-0035）。
//!
//! - `layout_engine`: `Taffy` Retained Tree によるレイアウトとヒットテスト逆変換
//! - `scene_ir`: `Main` / `ShadowBranch` 差分抽出、Z レイヤー分割、`Secure Chrome` の強制挿入
//! - `boot_screen`: 起動画面のシーン（四角形だけで組む）

pub mod boot_screen;
pub mod layout_engine;
pub mod scene_ir;

pub use boot_screen::boot_screen_frame;
pub use layout_engine::{
    ComputedNodeRect, HitTestResult, LayoutError, LayoutRect, LayoutSyncStats, RetainedLayoutEngine,
};
pub use scene_ir::{
    LAYER_MAIN, LAYER_SECURE_CHROME, LAYER_SHADOW_DIFF, LayerBuckets, QUAD_FLAG_ENABLED,
    QUAD_FLAG_HATCH_PATTERN, QUAD_FLAG_INTERACTIVE, QUAD_FLAG_SECURE_FRAME,
    QUAD_INSTANCE_BYTE_SIZE, QuadInstance, SceneDiffSummary, SceneError, SceneFrame,
    SceneIrBuilder, SecureChromeConfig, encode_instances_bytes,
};
