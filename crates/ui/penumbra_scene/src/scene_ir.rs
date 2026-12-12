use crate::layout_engine::{ComputedNodeRect, LayoutRect, is_button_kind};
use crate::text::{TextStyle, push_text, wrap};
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

/// ボタンの名前の文字色（有効）。
pub const LABEL_TEXT: [f32; 4] = [0.95, 0.97, 1.0, 1.0];
/// ボタンの名前の文字色（無効）。
pub const LABEL_TEXT_DISABLED: [f32; 4] = [0.55, 0.60, 0.68, 1.0];
/// AI のプレビュー（Layer 1）のボタンの名前の文字色。
pub const LABEL_TEXT_SHADOW: [f32; 4] = [0.85, 1.0, 0.90, 0.90];
/// アプリのカードの見出しの文字色（選択中）。
pub const CARD_TITLE_FOCUSED: [f32; 4] = [0.98, 0.80, 0.45, 1.0];
/// アプリのカードの見出しの文字色（選択外）。
pub const CARD_TITLE: [f32; 4] = [0.62, 0.67, 0.75, 1.0];
/// 異常終了したアプリのカードに出す文字色。
pub const STOPPED_TEXT: [f32; 4] = [1.0, 0.55, 0.45, 1.0];
/// `Secure Chrome`（Layer 2）の文字色。
pub const SECURE_CHROME_TEXT: [f32; 4] = [1.0, 0.88, 0.84, 1.0];

/// `Secure Chrome`（Layer 2）に描く文字。
///
/// Layer 2 のノードの名前（`label`）はドメインが作るので、アプリが紛らわしい文言を承認画面に
/// 出せないよう、カーネルが決めたこの文言だけを描く。知らない ID には何も描かない。
#[must_use]
pub fn secure_chrome_text(node_id: &str) -> Option<&'static str> {
    match node_id {
        "kernel:btn_approve" => Some("APPROVE [Y]"),
        "kernel:btn_reject" => Some("REJECT [N]"),
        "kernel:secure_chrome" => Some("IRREVERSIBLE ACTION - HUMAN APPROVAL REQUIRED"),
        _ => None,
    }
}

/// ボタンの中央に、2 行までに折り返した文字列を描く。
fn push_centered_label(
    out: &mut Vec<QuadInstance>,
    text: &str,
    rect: LayoutRect,
    color: [f32; 4],
    layer_and_flags: (u32, u32),
    viewport: (f32, f32),
) {
    const PADDING: f32 = 4.0;
    const LINE_GAP: f32 = 4.0;
    let style = TextStyle::UI;
    let lines = wrap(text, style, rect.width - 2.0 * PADDING, 2);
    let count = u8::try_from(lines.len()).map_or(f32::from(u8::MAX), f32::from);
    let total = count * style.line_height() + (count - 1.0).max(0.0) * LINE_GAP;
    let mut y = rect.y + ((rect.height - total) / 2.0).round();
    for line in &lines {
        let x = rect.x + ((rect.width - style.width(line)) / 2.0).round();
        push_text(out, line, (x, y), style, color, layer_and_flags, viewport);
        y += style.line_height() + LINE_GAP;
    }
}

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
        let viewport = (viewport_width, viewport_height);
        // Secure Chrome の文言は承認ボタンの行の右に置く
        let kernel_buttons = computed_nodes
            .iter()
            .filter(|n| n.layer_tag >= 2 && n.kind == "KernelButton")
            .map(|n| n.rect)
            .reduce(|a, b| {
                let (x, y) = (a.x.min(b.x), a.y.min(b.y));
                LayoutRect {
                    x,
                    y,
                    width: (a.x + a.width).max(b.x + b.width) - x,
                    height: (a.y + a.height).max(b.y + b.height) - y,
                }
            });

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
            let is_button = is_button_kind(&node.kind);
            if is_button {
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
                    if node.kind == "AppCard" {
                        push_card_title(&mut buckets.main_layer, node, viewport);
                    }
                    if is_button || node.kind == "StoppedNotice" {
                        let text_color = if node.kind == "StoppedNotice" {
                            STOPPED_TEXT
                        } else if node.enabled {
                            LABEL_TEXT
                        } else {
                            LABEL_TEXT_DISABLED
                        };
                        push_centered_label(
                            &mut buckets.main_layer,
                            &node.label,
                            node.rect,
                            text_color,
                            (LAYER_MAIN, 0),
                            viewport,
                        );
                    }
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
                    if is_button {
                        push_centered_label(
                            &mut buckets.shadow_diff_layer,
                            &node.label,
                            node.rect,
                            LABEL_TEXT_SHADOW,
                            (LAYER_SHADOW_DIFF, QUAD_FLAG_HATCH_PATTERN),
                            viewport,
                        );
                    }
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
                        if let Some(text) = secure_chrome_text(&node.id) {
                            push_secure_chrome_text(
                                &mut buckets.secure_chrome_layer,
                                node,
                                text,
                                kernel_buttons,
                                viewport,
                            );
                        }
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

/// アプリのカードの見出しを左上に描く。選択中のカードは色を変える。
fn push_card_title(out: &mut Vec<QuadInstance>, node: &ComputedNodeRect, viewport: (f32, f32)) {
    const INSET: f32 = 12.0;
    // 右上の終了ボタンの分を空ける
    const CLOSE_BUTTON: f32 = 32.0;
    let style = TextStyle::UI;
    let rect = node.rect;
    let line = crate::text::fit(&node.label, style, rect.width - 2.0 * INSET - CLOSE_BUTTON);
    let color = if node.enabled {
        CARD_TITLE_FOCUSED
    } else {
        CARD_TITLE
    };
    push_text(
        out,
        &line,
        (rect.x + INSET, rect.y + INSET),
        style,
        color,
        (LAYER_MAIN, 0),
        viewport,
    );
}

/// `Secure Chrome` の文言を描く。ボタンは中央に、承認枠は承認ボタンの行の右に置く。
fn push_secure_chrome_text(
    out: &mut Vec<QuadInstance>,
    node: &ComputedNodeRect,
    text: &str,
    kernel_buttons: Option<LayoutRect>,
    viewport: (f32, f32),
) {
    const PADDING: f32 = 16.0;
    let flags = (LAYER_SECURE_CHROME, 0);
    if node.kind == "KernelButton" {
        push_centered_label(out, text, node.rect, LABEL_TEXT, flags, viewport);
        return;
    }
    let rect = node.rect;
    let row = kernel_buttons.unwrap_or(LayoutRect {
        x: rect.x,
        y: rect.y,
        width: 0.0,
        height: rect.height,
    });
    let left = (rect.x + PADDING).max(row.x + row.width + 2.0 * PADDING);
    let right = rect.x + rect.width - PADDING;
    if right - left < TextStyle::UI.advance() {
        return;
    }
    let area = LayoutRect {
        x: left,
        y: row.y,
        width: right - left,
        height: row.height,
    };
    push_centered_label(out, text, area, SECURE_CHROME_TEXT, flags, viewport);
}

fn palette_for_node(node: &ComputedNodeRect) -> ([f32; 4], f32, f32) {
    match node.kind.as_str() {
        "RootWindow" | "Desktop" => ([0.08_f32, 0.10_f32, 0.14_f32, 1.0_f32], 0.0_f32, 0.0_f32),
        // 選択中のカード（`enabled`）は明るくする
        "AppCard" if node.enabled => ([0.12_f32, 0.15_f32, 0.21_f32, 1.0_f32], 1.5_f32, 10.0_f32),
        "AppCard" => ([0.09_f32, 0.11_f32, 0.15_f32, 1.0_f32], 1.0_f32, 10.0_f32),
        // 並べるためだけの入れ物は描かない
        "LauncherBar" | "CardRow" => ([0.0_f32; 4], 0.0_f32, 0.0_f32),
        "ShellButton" if node.enabled => {
            ([0.20_f32, 0.30_f32, 0.46_f32, 1.0_f32], 1.0_f32, 6.0_f32)
        }
        "ShellButton" => ([0.14_f32, 0.17_f32, 0.23_f32, 1.0_f32], 1.0_f32, 6.0_f32),
        "CardCloseButton" => ([0.30_f32, 0.18_f32, 0.20_f32, 1.0_f32], 1.0_f32, 4.0_f32),
        "StoppedNotice" => ([0.20_f32, 0.10_f32, 0.12_f32, 1.0_f32], 1.0_f32, 6.0_f32),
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
