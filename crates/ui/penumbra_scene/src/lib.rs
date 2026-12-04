//! Penumbra のシーンパイプライン（GPU 非依存、ADR-0011 / ADR-0019 / ADR-0035）。
//!
//! - `layout_engine`: `Taffy` Retained Tree によるレイアウトとヒットテスト逆変換
//! - `scene_ir`: `Main` / `ShadowBranch` 差分抽出、Z レイヤー分割、`Secure Chrome` の強制挿入
//! - `boot_screen`: 起動画面のシーン（四角形だけで組む）
//! - `workspace`: 複数のアプリの画面を、アプリごとのカードを並べた 1 つの木にまとめる
//! - `text`: 5x7 のビットマップ文字（ボタンの名前・下端の状態表示・起動画面の文字）

pub mod boot_screen;
pub mod layout_engine;
pub mod scene_ir;
pub mod text;
pub mod workspace;

pub use boot_screen::boot_screen_frame;
pub use layout_engine::{
    ComputedNodeRect, HitTestResult, LayoutError, LayoutRect, LayoutSyncStats, RetainedLayoutEngine,
};
pub use scene_ir::{
    LAYER_MAIN, LAYER_SECURE_CHROME, LAYER_SHADOW_DIFF, LayerBuckets, QUAD_FLAG_ENABLED,
    QUAD_FLAG_HATCH_PATTERN, QUAD_FLAG_INTERACTIVE, QUAD_FLAG_SECURE_FRAME,
    QUAD_INSTANCE_BYTE_SIZE, QuadInstance, SceneDiffSummary, SceneError, SceneFrame,
    SceneIrBuilder, SecureChromeConfig, encode_instances_bytes, secure_chrome_text,
};
