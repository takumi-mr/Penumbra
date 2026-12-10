use penumbra_core::core_types::ViewNodeIr;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use taffy::prelude::*;
use thiserror::Error;

/// `RetainedLayoutEngine` が返すエラー型。
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum LayoutError {
    #[error("taffy layout error: {0}")]
    Taffy(String),
    #[error("duplicate ViewNodeIr id '{0}' in layout tree")]
    DuplicateNodeId(String),
    #[error("invalid viewport dimensions ({width}x{height})")]
    InvalidViewport { width: String, height: String },
}

/// スクリーン座標系（左上原点・ピクセル単位）の矩形。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LayoutRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl LayoutRect {
    /// 指定座標 `(px, py)` がこの矩形の内部に含まれるか判定する。
    pub fn contains_point(&self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.x + self.width && py >= self.y && py < self.y + self.height
    }

    /// スクリーン座標矩形を `wgpu` コンポジタ向けの NDC（Normalized Device Coordinates）
    /// `[left_ndc, top_ndc, right_ndc, bottom_ndc]` へ変換する。
    /// `x in [0, width] -> [-1, 1]`, `y in [0, height] -> [1, -1]`。
    pub fn to_ndc(&self, viewport_width: f32, viewport_height: f32) -> [f32; 4] {
        let left = (self.x / viewport_width) * 2.0 - 1.0;
        let right = ((self.x + self.width) / viewport_width) * 2.0 - 1.0;
        let top = 1.0 - (self.y / viewport_height) * 2.0;
        let bottom = 1.0 - ((self.y + self.height) / viewport_height) * 2.0;
        [left, top, right, bottom]
    }
}

/// レイアウト解決後の単一ノード矩形および描画メタデータ。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComputedNodeRect {
    pub id: String,
    pub kind: String,
    pub label: String,
    pub enabled: bool,
    pub layer_tag: u8,
    pub diff_badge: Option<String>,
    pub rect: LayoutRect,
    pub z_order: u32,
}

/// `RetainedLayoutEngine::sync_and_compute` の Dirty 更新統計。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutSyncStats {
    pub created_nodes: usize,
    pub updated_nodes: usize,
    pub reused_clean_nodes: usize,
    pub removed_nodes: usize,
    pub layout_recomputed: bool,
}

/// ヒットテスト逆変換の結果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HitTestResult {
    pub node_id: String,
    pub kind: String,
    pub label: String,
    pub layer_tag: u8,
    pub enabled: bool,
    pub rect: LayoutRect,
    pub local_x: f32,
    pub local_y: f32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CachedNodeSignature {
    kind: String,
    label: String,
    enabled: bool,
    layer_tag: u8,
    diff_badge: Option<String>,
    children_ids: Vec<String>,
    style_version: u64,
}

/// 押せるボタンのノードの種類か。
pub(crate) fn is_button_kind(kind: &str) -> bool {
    matches!(
        kind,
        "ActionButton" | "KernelButton" | "ShellButton" | "CardCloseButton"
    )
}

fn uniform_rect(val: f32) -> Rect<LengthPercentage> {
    Rect {
        left: length(val),
        right: length(val),
        top: length(val),
        bottom: length(val),
    }
}

fn uniform_gap(val: f32) -> Size<LengthPercentage> {
    Size {
        width: length(val),
        height: length(val),
    }
}

fn default_style_for_node(node: &ViewNodeIr) -> Style {
    match node.kind.as_str() {
        "RootWindow" => Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            size: Size {
                width: percent(1.0_f32),
                height: percent(1.0_f32),
            },
            padding: uniform_rect(16.0_f32),
            gap: uniform_gap(12.0_f32),
            ..Style::default()
        },
        // ランチャーとカードの列を縦に並べる画面の根（`workspace`）。下端は状態表示の分を空ける
        "Desktop" => Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            size: Size {
                width: percent(1.0_f32),
                height: percent(1.0_f32),
            },
            padding: Rect {
                left: length(16.0_f32),
                right: length(16.0_f32),
                top: length(16.0_f32),
                bottom: length(16.0_f32 + crate::text::STATUS_BAR_HEIGHT),
            },
            gap: uniform_gap(16.0_f32),
            ..Style::default()
        },
        "LauncherBar" => Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            flex_shrink: 0.0_f32,
            size: Size {
                width: percent(1.0_f32),
                height: length(32.0_f32),
            },
            gap: uniform_gap(8.0_f32),
            ..Style::default()
        },
        // アプリのカードを横に並べ、残りの高さを使う
        "CardRow" => Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            flex_grow: 1.0_f32,
            min_size: Size {
                width: auto(),
                height: length(0.0_f32),
            },
            gap: uniform_gap(16.0_f32),
            ..Style::default()
        },
        "ShellButton" => Style {
            display: Display::Flex,
            size: Size {
                width: length(192.0_f32),
                height: length(32.0_f32),
            },
            ..Style::default()
        },
        // カードの右上に、見出しと同じ高さで重ねる
        "CardCloseButton" => Style {
            display: Display::Flex,
            position: Position::Absolute,
            inset: Rect {
                left: auto(),
                right: length(8.0_f32),
                top: length(6.0_f32),
                bottom: auto(),
            },
            size: Size {
                width: length(28.0_f32),
                height: length(24.0_f32),
            },
            ..Style::default()
        },
        // 1 つのアプリのカード。幅を等分し、上端に見出しの分を空ける
        "AppCard" => Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            flex_grow: 1.0_f32,
            flex_basis: length(0.0_f32),
            min_size: Size {
                width: length(0.0_f32),
                height: auto(),
            },
            padding: Rect {
                left: length(12.0_f32),
                right: length(12.0_f32),
                top: length(36.0_f32),
                bottom: length(12.0_f32),
            },
            gap: uniform_gap(12.0_f32),
            ..Style::default()
        },
        "ActionBar" | "ShadowOverlay" => Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            flex_wrap: FlexWrap::Wrap,
            size: Size {
                width: percent(1.0_f32),
                height: auto(),
            },
            min_size: Size {
                width: auto(),
                height: length(56.0_f32),
            },
            padding: uniform_rect(12.0_f32),
            gap: uniform_gap(8.0_f32),
            ..Style::default()
        },
        "ActionButton" | "KernelButton" => Style {
            display: Display::Flex,
            size: Size {
                width: length(192.0_f32),
                height: length(40.0_f32),
            },
            padding: uniform_rect(8.0_f32),
            ..Style::default()
        },
        "SecureChromeApprovalGate" => Style {
            display: Display::Flex,
            position: Position::Absolute,
            flex_direction: FlexDirection::Row,
            flex_wrap: FlexWrap::Wrap,
            inset: Rect {
                left: length(16.0_f32),
                right: length(16.0_f32),
                top: auto(),
                bottom: length(16.0_f32),
            },
            size: Size {
                width: auto(),
                height: length(96.0_f32),
            },
            padding: uniform_rect(16.0_f32),
            gap: uniform_gap(12.0_f32),
            ..Style::default()
        },
        _ => Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            min_size: Size {
                width: auto(),
                height: length(32.0_f32),
            },
            padding: uniform_rect(8.0_f32),
            gap: uniform_gap(6.0_f32),
            ..Style::default()
        },
    }
}

/// 第4層・Stage 1：`Taffy` Retained Tree ベースの高速レイアウトエンジン。
/// - 変更のあったノードのみ Dirty 更新し、未変更フレームは再計算をスキップする
/// - `Layer 0`（Main）→ `Layer 1`（Shadow Diff）→ `Layer 2`（`Secure Chrome`）の Z 順を強制する
/// - `Secure Chrome` 展開時は背景レイヤーへの対話クリックを遮断するヒットテスト逆変換を提供する
pub struct RetainedLayoutEngine {
    tree: TaffyTree<()>,
    id_to_taffy: HashMap<String, NodeId>,
    cached_signatures: HashMap<String, CachedNodeSignature>,
    custom_styles: HashMap<String, (u64, Style)>,
    style_epoch: u64,
    root_id: Option<String>,
    last_viewport_bits: Option<(u32, u32)>,
    computed_nodes: Vec<ComputedNodeRect>,
}

impl std::fmt::Debug for RetainedLayoutEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RetainedLayoutEngine")
            .field("retained_nodes", &self.id_to_taffy.len())
            .field("computed_nodes", &self.computed_nodes.len())
            .field("root_id", &self.root_id)
            .finish_non_exhaustive()
    }
}

impl Default for RetainedLayoutEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl RetainedLayoutEngine {
    pub fn new() -> Self {
        Self {
            tree: TaffyTree::new(),
            id_to_taffy: HashMap::new(),
            cached_signatures: HashMap::new(),
            custom_styles: HashMap::new(),
            style_epoch: 0,
            root_id: None,
            last_viewport_bits: None,
            computed_nodes: Vec::new(),
        }
    }

    /// 特定ノードにカスタム `Style` を設定し、次回 `sync_and_compute` で Dirty 更新させる。
    pub fn set_custom_style(&mut self, node_id: impl Into<String>, style: Style) {
        self.style_epoch = self.style_epoch.saturating_add(1);
        self.custom_styles
            .insert(node_id.into(), (self.style_epoch, style));
    }

    /// カスタム `Style` を解除してデフォルトレイアウトへ戻す。
    pub fn clear_custom_style(&mut self, node_id: &str) -> bool {
        self.custom_styles.remove(node_id).is_some()
    }

    /// `ViewNodeIr` ツリーを Retained Tree へ差分同期し、変更またはリサイズ時のみレイアウトを再計算する。
    pub fn sync_and_compute(
        &mut self,
        root: &ViewNodeIr,
        viewport_width: f32,
        viewport_height: f32,
    ) -> Result<LayoutSyncStats, LayoutError> {
        if !viewport_width.is_finite()
            || viewport_width <= 0.0
            || !viewport_height.is_finite()
            || viewport_height <= 0.0
        {
            return Err(LayoutError::InvalidViewport {
                width: viewport_width.to_string(),
                height: viewport_height.to_string(),
            });
        }

        let mut seen_ids = HashSet::new();
        let mut stats = LayoutSyncStats::default();
        let root_taffy = self.sync_subtree(root, &mut seen_ids, &mut stats)?;

        // 削除されたノードを Retained Tree から解放
        let stale_ids: Vec<String> = self
            .id_to_taffy
            .keys()
            .filter(|id| !seen_ids.contains(*id))
            .cloned()
            .collect();
        for stale in stale_ids {
            if let Some(taffy_id) = self.id_to_taffy.remove(&stale) {
                self.cached_signatures.remove(&stale);
                let _ = self.tree.remove(taffy_id);
                stats.removed_nodes += 1;
            }
        }

        let viewport_bits = (viewport_width.to_bits(), viewport_height.to_bits());
        let dirty = stats.created_nodes > 0
            || stats.updated_nodes > 0
            || stats.removed_nodes > 0
            || self.root_id.as_deref() != Some(root.id.as_str())
            || self.last_viewport_bits != Some(viewport_bits);

        if !dirty {
            stats.layout_recomputed = false;
            return Ok(stats);
        }

        self.tree
            .compute_layout(
                root_taffy,
                Size {
                    width: AvailableSpace::Definite(viewport_width),
                    height: AvailableSpace::Definite(viewport_height),
                },
            )
            .map_err(|e| LayoutError::Taffy(format!("{e:?}")))?;

        let mut flattened = Vec::with_capacity(seen_ids.len());
        self.flatten_dfs(root, 0.0, 0.0, &mut flattened)?;

        // Layer 0 -> Layer 1 -> Layer 2 (Secure Chrome) の順序を強制する安定ソート
        flattened.sort_by_key(|n| n.layer_tag);
        for (idx, item) in flattened.iter_mut().enumerate() {
            item.z_order = idx as u32;
        }

        self.root_id = Some(root.id.clone());
        self.last_viewport_bits = Some(viewport_bits);
        self.computed_nodes = flattened;
        stats.layout_recomputed = true;

        Ok(stats)
    }

    fn sync_subtree(
        &mut self,
        node: &ViewNodeIr,
        seen_ids: &mut HashSet<String>,
        stats: &mut LayoutSyncStats,
    ) -> Result<NodeId, LayoutError> {
        if !seen_ids.insert(node.id.clone()) {
            return Err(LayoutError::DuplicateNodeId(node.id.clone()));
        }

        let mut child_taffy_ids = Vec::with_capacity(node.children.len());
        let mut children_ids = Vec::with_capacity(node.children.len());
        for child in &node.children {
            children_ids.push(child.id.clone());
            child_taffy_ids.push(self.sync_subtree(child, seen_ids, stats)?);
        }

        let (style_version, style) = match self.custom_styles.get(&node.id) {
            Some((ver, custom)) => (*ver, custom.clone()),
            None => (0, default_style_for_node(node)),
        };

        let signature = CachedNodeSignature {
            kind: node.kind.clone(),
            label: node.label.clone(),
            enabled: node.enabled,
            layer_tag: node.layer_tag,
            diff_badge: node.diff_badge.clone(),
            children_ids,
            style_version,
        };

        if let Some(&existing_id) = self.id_to_taffy.get(&node.id) {
            let prev = self.cached_signatures.get(&node.id);
            if prev == Some(&signature) {
                stats.reused_clean_nodes += 1;
                return Ok(existing_id);
            }

            let children_changed = prev.is_none_or(|p| p.children_ids != signature.children_ids);
            let style_changed = prev.is_none_or(|p| {
                p.kind != signature.kind || p.style_version != signature.style_version
            });

            if style_changed {
                self.tree
                    .set_style(existing_id, style)
                    .map_err(|e| LayoutError::Taffy(format!("{e:?}")))?;
            }
            if children_changed {
                self.tree
                    .set_children(existing_id, &child_taffy_ids)
                    .map_err(|e| LayoutError::Taffy(format!("{e:?}")))?;
            }

            self.cached_signatures.insert(node.id.clone(), signature);
            stats.updated_nodes += 1;
            Ok(existing_id)
        } else {
            let taffy_id = if child_taffy_ids.is_empty() {
                self.tree.new_leaf(style)
            } else {
                self.tree.new_with_children(style, &child_taffy_ids)
            }
            .map_err(|e| LayoutError::Taffy(format!("{e:?}")))?;

            self.id_to_taffy.insert(node.id.clone(), taffy_id);
            self.cached_signatures.insert(node.id.clone(), signature);
            stats.created_nodes += 1;
            Ok(taffy_id)
        }
    }

    fn flatten_dfs(
        &self,
        node: &ViewNodeIr,
        parent_x: f32,
        parent_y: f32,
        out: &mut Vec<ComputedNodeRect>,
    ) -> Result<(), LayoutError> {
        let taffy_id = self
            .id_to_taffy
            .get(&node.id)
            .ok_or_else(|| LayoutError::Taffy(format!("missing node id '{}'", node.id)))?;
        let layout = self
            .tree
            .layout(*taffy_id)
            .map_err(|e| LayoutError::Taffy(format!("{e:?}")))?;

        let abs_x = parent_x + layout.location.x;
        let abs_y = parent_y + layout.location.y;

        out.push(ComputedNodeRect {
            id: node.id.clone(),
            kind: node.kind.clone(),
            label: node.label.clone(),
            enabled: node.enabled,
            layer_tag: node.layer_tag,
            diff_badge: node.diff_badge.clone(),
            rect: LayoutRect {
                x: abs_x,
                y: abs_y,
                width: layout.size.width,
                height: layout.size.height,
            },
            z_order: 0,
        });

        for child in &node.children {
            self.flatten_dfs(child, abs_x, abs_y, out)?;
        }
        Ok(())
    }

    /// Z オーダー昇順（`Layer 0 -> Layer 1 -> Layer 2`）の計算済みノード一覧を返す。
    pub fn computed_nodes(&self) -> &[ComputedNodeRect] {
        &self.computed_nodes
    }

    /// ID 指定で計算済み矩形を検索する。
    pub fn node_rect(&self, node_id: &str) -> Option<&ComputedNodeRect> {
        self.computed_nodes.iter().find(|n| n.id == node_id)
    }

    /// 現在 `Layer 2`（`Secure Chrome`）が表示中かどうかを返す。
    pub fn has_secure_chrome(&self) -> bool {
        self.computed_nodes.iter().any(|n| n.layer_tag == 2)
    }

    /// スクリーン座標 `(px, py)` にある最前面ノードをヒットテスト逆変換で特定する。
    pub fn hit_test(&self, px: f32, py: f32) -> Option<HitTestResult> {
        for node in self.computed_nodes.iter().rev() {
            if node.rect.contains_point(px, py) {
                return Some(HitTestResult {
                    node_id: node.id.clone(),
                    kind: node.kind.clone(),
                    label: node.label.clone(),
                    layer_tag: node.layer_tag,
                    enabled: node.enabled,
                    rect: node.rect,
                    local_x: px - node.rect.x,
                    local_y: py - node.rect.y,
                });
            }
        }
        None
    }

    /// 有効化されたインタラクティブボタンを対象にヒットテスト逆変換を行う。
    /// `Secure Chrome`（`layer_tag == 2`）が展開中の場合、背景レイヤー（`layer_tag < 2`）への
    /// クリックはモーダル保護としてすべて遮断（`None`）する。
    pub fn hit_test_interactive(&self, px: f32, py: f32) -> Option<HitTestResult> {
        let secure_chrome_active = self.has_secure_chrome();
        for node in self.computed_nodes.iter().rev() {
            if secure_chrome_active && node.layer_tag < 2 {
                return None;
            }
            if is_button_kind(&node.kind) && node.enabled && node.rect.contains_point(px, py) {
                return Some(HitTestResult {
                    node_id: node.id.clone(),
                    kind: node.kind.clone(),
                    label: node.label.clone(),
                    layer_tag: node.layer_tag,
                    enabled: node.enabled,
                    rect: node.rect,
                    local_x: px - node.rect.x,
                    local_y: py - node.rect.y,
                });
            }
        }
        None
    }
}
