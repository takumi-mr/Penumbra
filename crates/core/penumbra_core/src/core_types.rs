use penumbra_capability::SideEffectLevel;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::fmt::Debug;

/// 単調増加する状態リビジョン番号。
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct Revision(pub u64);

impl Revision {
    pub fn next(self) -> Self {
        Self(self.0 + 1)
    }
}

/// 分散ノード間同期（Milestone 4 の QUIC/gRPC `ActionDelta` 同期）に備えた
/// Hybrid Logical Clock (HLC)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct HlcTimestamp {
    pub physical_ms: u64,
    pub logical: u32,
    pub node_id: u32,
}

impl HlcTimestamp {
    /// `now_ms`（注入された時計の現在時刻、ADR-0048）を物理時刻として初期化する。
    pub fn new(node_id: u32, now_ms: u64) -> Self {
        Self {
            physical_ms: now_ms,
            logical: 0,
            node_id,
        }
    }

    /// ローカルイベント発生時にクロックを単調前進させる。`now` は注入された時計の現在時刻。
    pub fn tick(&mut self, now: u64) -> Self {
        if now > self.physical_ms {
            self.physical_ms = now;
            self.logical = 0;
        } else {
            self.logical = self.logical.saturating_add(1);
        }
        *self
    }

    /// リモートノードから受信した HLC とマージして因果順序を保つ。`now` は注入された時計の現在時刻。
    pub fn merge(&mut self, remote: HlcTimestamp, now: u64) -> Self {
        let max_phys = now.max(self.physical_ms).max(remote.physical_ms);
        if max_phys == self.physical_ms && max_phys == remote.physical_ms {
            self.logical = self.logical.max(remote.logical).saturating_add(1);
        } else if max_phys == self.physical_ms {
            self.logical = self.logical.saturating_add(1);
        } else if max_phys == remote.physical_ms {
            self.physical_ms = remote.physical_ms;
            self.logical = remote.logical.saturating_add(1);
        } else {
            self.physical_ms = max_phys;
            self.logical = 0;
        }
        *self
    }
}

/// 個々のアクションが持つメタデータ（Capability検証・MCP公開・動的リスク評価の共通情報）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionMeta {
    pub name: String,
    pub resource: String,
    pub side_effect: SideEffectLevel,
    pub cost: u32,
    pub risk_score: u8,
    pub summary: String,
    /// 外部通信・外部 API 呼び出し先（未知宛先検知用）。
    pub external_destination: Option<String>,
    /// 金銭取引・決済を伴う場合の金額（異常金額検知用）。
    pub monetary_amount: Option<u64>,
}

/// Dual Projection の AI 向け射影（Semantic Projection）：MCP ツール定義。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpToolSpec {
    pub name: String,
    pub description: String,
    pub side_effect: SideEffectLevel,
    pub input_schema: serde_json::Value,
    /// 現在の State / Computed に対して `#[guard]` 条件を満たしているか。
    pub guard_passed: bool,
    pub guard_reason: Option<String>,
}

/// Dual Projection の人間向け射影（Pixel Projection）のシーン中間表現（`ViewNodeIr`）。
/// Milestone 2 の `Taffy` レイアウト・`wgpu` コンポジタへそのまま入力可能な構造。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewNodeIr {
    pub id: String,
    pub kind: String,
    pub label: String,
    pub enabled: bool,
    /// Layer 0 = Main UI, Layer 1 = AI Shadow Diff, Layer 2 = Secure Chrome
    pub layer_tag: u8,
    pub diff_badge: Option<String>,
    pub children: Vec<ViewNodeIr>,
}

/// Main 状態と `ShadowBranch` 状態の意味単位差分。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StateDiff {
    pub entries: Vec<DiffEntry>,
}

impl StateDiff {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffEntry {
    pub path: String,
    pub kind: DiffKind,
    pub before: Option<String>,
    pub after: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiffKind {
    Added,
    Modified,
    Removed,
}

/// 純粋遷移関数（`Transition`）の出力。
/// 状態遷移は完全に決定論的であり、副作用は直接実行せず `pending_effect` としてデータで返す。
#[derive(Debug)]
pub struct TransitionOutput<D: StateDomain + ?Sized> {
    pub new_state: D::State,
    pub pending_effect: Option<D::Effect>,
    pub read_result: Option<serde_json::Value>,
}

impl<D: StateDomain + ?Sized> Clone for TransitionOutput<D> {
    fn clone(&self) -> Self {
        Self {
            new_state: self.new_state.clone(),
            pending_effect: self.pending_effect.clone(),
            read_result: self.read_result.clone(),
        }
    }
}

/// OSコアランタイム（`OsCoreStore`）に載せるアプリケーション／システムサービスドメインの契約。
/// 永続データ構造（`imbl`）・純粋遷移・並列 `Computed`・隔離 `Effect`・Dual Projection を統一する。
///
/// このトレイトは純粋な部分のみを定義する。承認済み `Effect` の非同期実行は
/// ランタイム側の `EffectExecutor` トレイト（`penumbra_store`）が担う（ADR-0030）。
pub trait StateDomain: Send + Sync + 'static {
    type State: Clone + Send + Sync + Debug + Serialize + 'static;
    type Computed: Clone + Send + Sync + Debug + Serialize + 'static;
    type Action: Clone + Send + Sync + Debug + Serialize + DeserializeOwned + 'static;
    type Effect: Clone + Send + Sync + Debug + Serialize + 'static;
    type EffectResult: Clone + Send + Sync + Debug + Serialize + 'static;

    /// ドメイン名（MCPリソースURIやログ識別子に使用）。
    fn domain_name() -> &'static str;

    /// 初期不変状態を生成する。
    fn initial_state() -> Self::State;

    /// `State` から派生状態 `Computed` を純粋計算する（必要に応じ Rayon 並列評価を使用）。
    fn compute(state: &Self::State) -> Self::Computed;

    /// アクションの副作用レベル・リソースパス・コスト等のメタデータを返す。
    fn action_meta(action: &Self::Action) -> ActionMeta;

    /// `#[guard]` 実行前提条件を検証する。UI の `enabled` と MCP ツール活性の両方で同一条件が使われる。
    fn check_guard(
        state: &Self::State,
        computed: &Self::Computed,
        action: &Self::Action,
    ) -> Result<(), String>;

    /// 純粋な状態遷移（非同期・I/O禁止・決定論的）。
    fn transition(state: &Self::State, action: &Self::Action) -> TransitionOutput<Self>;

    /// 非同期 `Effect` の完了結果を不変状態へ反映する純粋関数。
    fn apply_effect_result(state: &Self::State, result: Self::EffectResult) -> Self::State;

    /// `Main` 状態と `ShadowBranch` 状態の意味単位差分を抽出する。
    fn diff_states(base: &Self::State, draft: &Self::State) -> StateDiff;

    /// Semantic Projection：現在の状態と `#[guard]` に基づく全 MCP ツール定義を射影する。
    fn project_mcp_tools(state: &Self::State, computed: &Self::Computed) -> Vec<McpToolSpec>;

    /// Pixel Projection：確定UI・AI差分ハイライト・Secure Chrome を含む宣言的 `ViewNodeIR` を射影する。
    fn project_view(
        main: &Self::State,
        main_computed: &Self::Computed,
        shadow: Option<(&Self::State, &Self::Computed)>,
        awaiting_approval: bool,
    ) -> ViewNodeIr;

    /// MCP `tools/call` のツール名と JSON 引数から型付き `Action` へデシリアライズする。
    fn parse_mcp_call(tool_name: &str, args: serde_json::Value) -> Result<Self::Action, String>;

    /// 状態の Merkle 葉集合への投影（`feat/merkle-hlc-sync`、ADR-0062）。
    ///
    /// 既定では状態全体のシリアライズを 1 葉にする（`state_digest` と同等の被覆）。
    /// 細かい単位で差分検証・包含証明したいドメイン（VFS など）はこれを上書きし、
    /// シリアライズから外れるフィールド（blob など）を含めた安定なキーの葉を返す。
    /// 葉のキーはドメイン内で一意・安定（状態の変化で変わらない）であること。
    fn merkle_leaves(state: &Self::State) -> Vec<crate::merkle::MerkleLeaf> {
        crate::merkle::default_merkle_leaves::<Self>(state)
    }

    /// このドメインが追記型のコミット履歴を持つか（既定は `false`、ADR-0081）。
    ///
    /// `false` のドメインでは、ストアは承認・Effect 結果の適用でコミットを封印せず、
    /// `Commit` / `Restore` の複製ログも出さない（リビジョンや複製ログは従来どおり）。
    const SUPPORTS_HISTORY: bool = false;

    /// 現在の作業状態が履歴の先頭（head）に対して未コミットの差分を持つか
    /// （`feat/vfs-history`、ADR-0081）。
    ///
    /// 既定は `false`（履歴を持たないドメイン）。履歴を持つドメインは、Effect の結果適用後に
    /// ツリーが変わった場合などに `true` を返し、ストアが `seal_commit` を呼ぶ契機にする。
    fn has_uncommitted_changes(_state: &Self::State) -> bool {
        false
    }

    /// 現在の作業状態を新しいコミットとして封印する（追記型履歴、`feat/vfs-history`、ADR-0081）。
    ///
    /// `meta` はストアが所有するメタデータ（HLC・起点・承認者・来歴ダイジェスト）。既定は
    /// 状態をそのまま返す（履歴を持たないドメインは何も変えない）。
    fn seal_commit(state: &Self::State, _meta: &crate::history::CommitMeta) -> Self::State {
        state.clone()
    }

    /// 過去のコミット（`target_id`）を復元し、その復元を「新しいコミット」として封印する
    /// （履歴は書き換えない、`feat/vfs-history`、ADR-0081）。既定は未対応として `Err`。
    fn restore_commit(
        _state: &Self::State,
        _target_id: &str,
        _meta: &crate::history::CommitMeta,
    ) -> Result<Self::State, String> {
        Err("history restore is not supported by this domain".to_string())
    }

    /// 履歴の head コミットの ID（16 進）。既定は `None`（履歴を持たないドメイン）。
    ///
    /// ストアは承認の前後で比べ、承認がコミットを封印したかを判定に使う（ADR-0089）。
    fn history_head(_state: &Self::State) -> Option<String> {
        None
    }

    /// ブランチの承認・却下を判定台帳へ追記する（`feat/approval-ledger`、ADR-0089）。
    ///
    /// コミットはツリーが変わったときだけ封印される（ADR-0082）ため、承認と却下の記録は
    /// 台帳に別に残す。既定は状態をそのまま返す（履歴を持たないドメインは記録しない）。
    fn record_decision(state: &Self::State, _entry: &crate::ledger::DecisionEntry) -> Self::State {
        state.clone()
    }
}
