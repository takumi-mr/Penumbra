use crate::layout_engine::{ComputedNodeRect, LayoutRect};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use thiserror::Error;

/// レイヤー定数（`wgpu` コンポジタの 3 レイヤー Instanced Rendering 用）。
pub const LAYER_MAIN: u32 = 0;
pub const LAYER_SHADOW_DIFF: u32 = 1;
pub const LAYER_SECURE_CHROME: u32 = 2;

/// `QuadInstance::flags` のビットマスク定数。
pub const QUAD_FLAG_ENABLED: u32 = 1 << 0;
pub const QUAD_FLAG_HATCH_PATTERN: u32 = 1 << 1;
pub const QUAD_FLAG_SECURE_FRAME: u32 = 1 << 2;
pub const QUAD_FLAG_INTERACTIVE: u32 = 1 << 3;

/// WGSL インスタンスバッファの 1 インスタンスあたりバイトサイズ（48 bytes）。
pub const QUAD_INSTANCE_BYTE_SIZE: usize = 48;

/// `SceneIrBuilder` が返すエラー型。
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SceneError {
    #[error("invalid viewport dimensions ({width}x{height})")]
    InvalidViewport { width: String, height: String },
    #[error("spoofed Secure Chrome node '{node_id}' attempted to enter kernel layer 2")]
    SpoofedSecureChrome { node_id: String },
}

/// GPU インスタンス描画用の 48 バイト矩形プリミティブ（`wgpu` Instanced Draw Call 入力）。
/// 100% Safe Rust でバイト列へパックでき、`unsafe` や `bytemuck` derive を必要としない。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct QuadInstance {
    /// `[left_ndc, top_ndc, right_ndc, bottom_ndc]`
    pub ndc_bounds: [f32; 4],
    /// Linear RGBA カラー
    pub color: [f32; 4],
    /// `0` = Main UI, `1` = AI Shadow Diff, `2` = Secure Chrome
    pub layer_tag: u32,
    /// `QUAD_FLAG_*` のビット組み合わせ
    pub flags: u32,
    pub border_width_px: f32,
    pub corner_radius_px: f32,
}

impl QuadInstance {
    /// WGSL インスタンスレイアウト（48 バイト）と完全一致するネイティブエンディアンバイト列へ変換する。
    pub fn to_bytes(&self) -> [u8; QUAD_INSTANCE_BYTE_SIZE] {
        let mut buf = [0_u8; QUAD_INSTANCE_BYTE_SIZE];
        for (idx, val) in self.ndc_bounds.iter().enumerate() {
            let offset = idx * 4;
            buf[offset..offset + 4].copy_from_slice(&val.to_ne_bytes());
        }
        for (idx, val) in self.color.iter().enumerate() {
            let offset = 16 + idx * 4;
            buf[offset..offset + 4].copy_from_slice(&val.to_ne_bytes());
        }
        buf[32..36].copy_from_slice(&self.layer_tag.to_ne_bytes());
        buf[36..40].copy_from_slice(&self.flags.to_ne_bytes());
        buf[40..44].copy_from_slice(&self.border_width_px.to_ne_bytes());
        buf[44..48].copy_from_slice(&self.corner_radius_px.to_ne_bytes());
        buf
    }
}

/// `QuadInstance` スライスを `wgpu::Queue::write_buffer` 向けの連続バイト列へエンコードする。
pub fn encode_instances_bytes(instances: &[QuadInstance]) -> Vec<u8> {
    let mut out = Vec::with_capacity(instances.len() * QUAD_INSTANCE_BYTE_SIZE);
    for inst in instances {
        out.extend_from_slice(&inst.to_bytes());
    }
    out
}

/// Z レイヤー別に分割されたインスタンスバケット。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LayerBuckets {
    pub main_layer: Vec<QuadInstance>,
    pub shadow_diff_layer: Vec<QuadInstance>,
    pub secure_chrome_layer: Vec<QuadInstance>,
}

/// カーネル保護 UI（`Secure Chrome`）の外周警告枠および背景スクリム設定。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SecureChromeConfig {
    pub border_thickness_px: f32,
    pub border_color: [f32; 4],
    pub backdrop_scrim_color: [f32; 4],
}

impl Default for SecureChromeConfig {
    fn default() -> Self {
        Self {
            border_thickness_px: 8.0_f32,
            border_color: [0.95_f32, 0.25_f32, 0.18_f32, 0.96_f32],
            backdrop_scrim_color: [0.04_f32, 0.05_f32, 0.08_f32, 0.45_f32],
        }
    }
}

/// `SceneFrame` 内の AI 差分ハイライトおよび保護枠注入サマリー。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SceneDiffSummary {
    pub changed_button_ids: Vec<String>,
    pub state_diff_count: usize,
    pub secure_chrome_injected: bool,
}

/// 1 フレーム分の 3 レイヤー合成済みシーン IR。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SceneFrame {
    pub viewport_width: f32,
    pub viewport_height: f32,
    pub buckets: LayerBuckets,
    /// `Layer 0 -> Layer 1 -> Layer 2` の順で平坦化された最終インスタンス配列。
    pub instances: Vec<QuadInstance>,
    pub diff_summary: SceneDiffSummary,
}

impl SceneFrame {
    pub fn instance_count(&self) -> usize {
        self.instances.len()
    }

    pub fn to_gpu_bytes(&self) -> Vec<u8> {
        encode_instances_bytes(&self.instances)
    }
}

/// 第4層・Stage 2：レイアウト済みノード列から 3 レイヤー `SceneFrame` を構築するビルダー。
/// - `Main` と `ShadowBranch` で活性状態が変化した UI 要素を検出し、Layer 1 ハッチング重畳を追加
/// - 非カーネルノードによる `Layer 2` スプーフィングを構造的に拒否
/// - 承認待ち時は `Secure Chrome` 背景スクリムと最前面外周警告枠を配列最後尾へ強制挿入
#[derive(Debug, Clone, Default)]
pub struct SceneIrBuilder {
    pub config: SecureChromeConfig,
}

impl SceneIrBuilder {
    pub fn new(config: SecureChromeConfig) -> Self {
        Self { config }
    }

    /// レイアウト済みノード列から `SceneFrame` を生成する。
    pub fn build_frame(
        &self,
        computed_nodes: &[ComputedNodeRect],
        viewport_width: f32,
        viewport_height: f32,
        awaiting_approval: bool,
        state_diff_count: usize,
    ) -> Result<SceneFrame, SceneError> {
        if !viewport_width.is_finite()
            || viewport_width <= 0.0_f32
            || !viewport_height.is_finite()
            || viewport_height <= 0.0_f32
        {
            return Err(SceneError::InvalidViewport {
                width: viewport_width.to_string(),
                height: viewport_height.to_string(),
            });
        }

        // 1. Layer 0 (Main UI) の状態をインデックス化し、Layer 1 との差分比較に備える
        let mut main_nodes: HashMap<&str, (bool, LayoutRect)> = HashMap::new();
        for node in computed_nodes {
            if node.layer_tag == 0 {
                main_nodes.insert(node.id.as_str(), (node.enabled, node.rect));
            }
        }

        let mut buckets = LayerBuckets::default();
        let mut changed_button_ids = Vec::new();

        for node in computed_nodes {
            // スプーフィング防止: カーネル予約プレフィックス ("kernel:") 以外は Layer 2 以上を名乗れない
            if node.layer_tag >= 2 && !node.id.starts_with("kernel:") {
                return Err(SceneError::SpoofedSecureChrome {
                    node_id: node.id.clone(),
                });
            }

            let ndc = node.rect.to_ndc(viewport_width, viewport_height);
            let mut flags = 0_u32;
            if node.enabled {
                flags |= QUAD_FLAG_ENABLED;
            }
            if node.kind == "ActionButton" || node.kind == "KernelButton" {
                flags |= QUAD_FLAG_INTERACTIVE;
            }

            let (color, border_width_px, corner_radius_px) = palette_for_node(node);

            match node.layer_tag {
                0 => {
                    buckets.main_layer.push(QuadInstance {
                        ndc_bounds: ndc,
                        color,
                        layer_tag: LAYER_MAIN,
                        flags,
                        border_width_px,
                        corner_radius_px,
                    });
                }
                1 => {
                    // Main と Shadow で有効状態が変化したボタンには、Main 側座標へ直接緑ハッチングを重畳
                    if let Some(base_id) = node.id.strip_prefix("shadow:") {
                        if let Some(&(main_enabled, main_rect)) = main_nodes.get(base_id) {
                            if main_enabled != node.enabled {
                                changed_button_ids.push(base_id.to_string());
                                buckets.shadow_diff_layer.push(QuadInstance {
                                    ndc_bounds: main_rect.to_ndc(viewport_width, viewport_height),
                                    color: [0.15_f32, 0.88_f32, 0.48_f32, 0.36_f32],
                                    layer_tag: LAYER_SHADOW_DIFF,
                                    flags: flags | QUAD_FLAG_HATCH_PATTERN,
                                    border_width_px: 2.0_f32,
                                    corner_radius_px: 6.0_f32,
                                });
                            }
                        }
                    }

                    buckets.shadow_diff_layer.push(QuadInstance {
                        ndc_bounds: ndc,
                        color,
                        layer_tag: LAYER_SHADOW_DIFF,
                        flags: flags | QUAD_FLAG_HATCH_PATTERN,
                        border_width_px,
                        corner_radius_px,
                    });
                }
                _ => {
                    if awaiting_approval {
                        buckets.secure_chrome_layer.push(QuadInstance {
                            ndc_bounds: ndc,
                            color,
                            layer_tag: LAYER_SECURE_CHROME,
                            flags,
                            border_width_px,
                            corner_radius_px,
                        });
                    }
                }
            }
        }

        if awaiting_approval {
            // 背景スクリムを Layer 2 先頭（kernel UI の背面・Layer 0/1 の前面）へ挿入
            buckets.secure_chrome_layer.insert(
                0,
                QuadInstance {
                    ndc_bounds: [-1.0_f32, 1.0_f32, 1.0_f32, -1.0_f32],
                    color: self.config.backdrop_scrim_color,
                    layer_tag: LAYER_SECURE_CHROME,
                    flags: 0,
                    border_width_px: 0.0_f32,
                    corner_radius_px: 0.0_f32,
                },
            );

            // 画面外周4辺のカーネル保護警告枠を配列の最後尾へ強制挿入（いかなるアプリ要素も覆い隠せない）
            let t = self.config.border_thickness_px;
            let border_rects = [
                LayoutRect {
                    x: 0.0_f32,
                    y: 0.0_f32,
                    width: viewport_width,
                    height: t,
                },
                LayoutRect {
                    x: 0.0_f32,
                    y: (viewport_height - t).max(0.0_f32),
                    width: viewport_width,
                    height: t,
                },
                LayoutRect {
                    x: 0.0_f32,
                    y: 0.0_f32,
                    width: t,
                    height: viewport_height,
                },
                LayoutRect {
                    x: (viewport_width - t).max(0.0_f32),
                    y: 0.0_f32,
                    width: t,
                    height: viewport_height,
                },
            ];
            for rect in border_rects {
                buckets.secure_chrome_layer.push(QuadInstance {
                    ndc_bounds: rect.to_ndc(viewport_width, viewport_height),
                    color: self.config.border_color,
                    layer_tag: LAYER_SECURE_CHROME,
                    flags: QUAD_FLAG_SECURE_FRAME,
                    border_width_px: 0.0_f32,
                    corner_radius_px: 0.0_f32,
                });
            }
        }

        let total = buckets.main_layer.len()
            + buckets.shadow_diff_layer.len()
            + buckets.secure_chrome_layer.len();
        let mut instances = Vec::with_capacity(total);
        instances.extend_from_slice(&buckets.main_layer);
        instances.extend_from_slice(&buckets.shadow_diff_layer);
        instances.extend_from_slice(&buckets.secure_chrome_layer);

        Ok(SceneFrame {
            viewport_width,
            viewport_height,
            buckets,
            instances,
            diff_summary: SceneDiffSummary {
                changed_button_ids,
                state_diff_count,
                secure_chrome_injected: awaiting_approval,
            },
        })
    }
}

fn palette_for_node(node: &ComputedNodeRect) -> ([f32; 4], f32, f32) {
    match node.kind.as_str() {
        "RootWindow" => ([0.08_f32, 0.10_f32, 0.14_f32, 1.0_f32], 0.0_f32, 0.0_f32),
        "ActionBar" => ([0.13_f32, 0.16_f32, 0.22_f32, 1.0_f32], 1.0_f32, 8.0_f32),
        "ActionButton" if node.layer_tag == 1 => {
            if node.enabled {
                ([0.16_f32, 0.80_f32, 0.45_f32, 0.42_f32], 1.5_f32, 6.0_f32)
            } else {
                ([0.25_f32, 0.45_f32, 0.35_f32, 0.22_f32], 1.0_f32, 6.0_f32)
            }
        }
        "ActionButton" => {
            if node.enabled {
                ([0.22_f32, 0.46_f32, 0.88_f32, 1.0_f32], 1.0_f32, 6.0_f32)
            } else {
                ([0.22_f32, 0.25_f32, 0.30_f32, 0.70_f32], 1.0_f32, 6.0_f32)
            }
        }
        "ShadowOverlay" => ([0.10_f32, 0.55_f32, 0.32_f32, 0.28_f32], 2.0_f32, 8.0_f32),
        "SecureChromeApprovalGate" => ([0.16_f32, 0.08_f32, 0.10_f32, 0.96_f32], 2.5_f32, 10.0_f32),
        "KernelButton" => {
            if node.id.contains("approve") {
                ([0.16_f32, 0.72_f32, 0.38_f32, 1.0_f32], 1.5_f32, 6.0_f32)
            } else {
                ([0.82_f32, 0.22_f32, 0.22_f32, 1.0_f32], 1.5_f32, 6.0_f32)
            }
        }
        _ => ([0.18_f32, 0.20_f32, 0.25_f32, 1.0_f32], 1.0_f32, 4.0_f32),
    }
}
