use arc_swap::ArcSwap;
use penumbra_capability::CapabilityToken;
use penumbra_capability::env::Clock;
use penumbra_core::core_types::{McpToolSpec, StateDomain, ViewNodeIr};
use penumbra_core::runtime_model::{BranchId, Snapshot};
#[cfg(not(miri))]
use rayon::prelude::*;
use std::sync::Arc;

/// 依存関係のない2つの派生計算（Computed DAG の同一階層ノード）を
/// Rayon のワークスティーリングプール上で並列評価する。
/// Miri 実行時は未定義動作検査のため決定論的な逐次評価へフォールバックする。
pub fn parallel_compute_2<A, B, FA, FB>(fa: FA, fb: FB) -> (A, B)
where
    A: Send,
    B: Send,
    FA: FnOnce() -> A + Send,
    FB: FnOnce() -> B + Send,
{
    #[cfg(miri)]
    {
        (fa(), fb())
    }
    #[cfg(not(miri))]
    {
        rayon::join(fa, fb)
    }
}

/// 依存関係のない3つの派生計算を Rayon 上で並列評価する。
pub fn parallel_compute_3<A, B, C, FA, FB, FC>(fa: FA, fb: FB, fc: FC) -> (A, B, C)
where
    A: Send,
    B: Send,
    FA: FnOnce() -> A + Send,
    FB: FnOnce() -> B + Send,
    C: Send,
    FC: FnOnce() -> C + Send,
{
    #[cfg(miri)]
    {
        (fa(), fb(), fc())
    }
    #[cfg(not(miri))]
    {
        let (a, (b, c)) = rayon::join(fa, || rayon::join(fb, fc));
        (a, b, c)
    }
}

/// 不変コレクション要素群に対して Rayon 並列マップ評価を実行する。
pub fn parallel_map_slice<T, R, F>(items: &[T], f: F) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync + Send,
{
    #[cfg(miri)]
    {
        items.iter().map(f).collect()
    }
    #[cfg(not(miri))]
    {
        items.par_iter().map(f).collect()
    }
}

/// `ArcSwap` を介して `OsCoreStore` の不変スナップショットをロックフリー・ゼロコピーで読み取るビュー。
/// コンポジタ（120Hz描画）および MCP ルーター（並列読取）から同時に安全にアクセス可能。
pub struct McpReadView<D: StateDomain> {
    published: Arc<ArcSwap<Snapshot<D>>>,
    /// トークンの期限判定に使う時計（ADR-0048）。
    clock: Arc<dyn Clock>,
}

impl<D: StateDomain> std::fmt::Debug for McpReadView<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpReadView")
            .field("domain", &D::domain_name())
            .finish_non_exhaustive()
    }
}

impl<D: StateDomain> Clone for McpReadView<D> {
    fn clone(&self) -> Self {
        Self {
            published: self.published.clone(),
            clock: self.clock.clone(),
        }
    }
}

impl<D: StateDomain> McpReadView<D> {
    pub fn new(published: Arc<ArcSwap<Snapshot<D>>>, clock: Arc<dyn Clock>) -> Self {
        Self { published, clock }
    }

    /// ナノ秒オーダーのロックフリー読取で最新の不変スナップショットを取得する。
    pub fn snapshot(&self) -> Arc<Snapshot<D>> {
        self.published.load_full()
    }

    /// Semantic Projection：
    /// 現在のアクティブな `CapabilityToken` と、現在状態の `#[guard]` 条件の両方を満たす
    /// MCP ツールのみを動的にフィルタリングして返す。
    pub fn active_mcp_tools(
        &self,
        token: &CapabilityToken,
        branch_id: Option<BranchId>,
    ) -> Vec<McpToolSpec> {
        let snap = self.snapshot();
        let now_ms = self.clock.now_ms();

        let (state, computed) = match branch_id.and_then(|id| snap.shadow_branches.get(&id)) {
            Some(branch) => (&branch.draft_state, &branch.draft_computed),
            None => (&snap.main_state, &snap.main_computed),
        };

        D::project_mcp_tools(state, computed)
            .into_iter()
            .filter(|tool| {
                tool.guard_passed && token.permits_tool(&tool.name, tool.side_effect, now_ms)
            })
            .collect()
    }

    /// 診断・デバッグ用：フィルタ前の全ツールとそれぞれの `guard` 評価結果を返す。
    pub fn all_mcp_tools(&self, branch_id: Option<BranchId>) -> Vec<McpToolSpec> {
        let snap = self.snapshot();
        let (state, computed) = match branch_id.and_then(|id| snap.shadow_branches.get(&id)) {
            Some(branch) => (&branch.draft_state, &branch.draft_computed),
            None => (&snap.main_state, &snap.main_computed),
        };
        D::project_mcp_tools(state, computed)
    }

    /// Pixel Projection：
    /// Main 状態・`ShadowBranch` 差分・Secure Chrome（承認待ち枠）を統合した `ViewNodeIR` を生成する。
    pub fn project_view(&self) -> ViewNodeIr {
        let snap = self.snapshot();
        let shadow = snap
            .primary_shadow()
            .map(|b| (&b.draft_state, &b.draft_computed));
        let awaiting = snap.has_pending_approval();
        D::project_view(&snap.main_state, &snap.main_computed, shadow, awaiting)
    }
}
