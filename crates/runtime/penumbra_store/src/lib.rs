//! Penumbra のコアランタイム（ADR-0003 / ADR-0005 / ADR-0030）。
//!
//! 単一ライタの `OsCoreStore` イベントループ、`ShadowBranch` の自動リベース、承認済み `Effect` の
//! 非同期実行（`EffectExecutor`）、`ArcSwap` によるロックフリーなスナップショット公開を提供する。
//! `workers` は Rayon による並列 `Computed` 評価ヘルパーと MCP 向け読取ビュー。
//! `Irreversible` な Effect のコミットには、承認者本人の署名デバイスによる署名を要求する（ADR-0041）。
//! プライマリは Main の変更を複製ログとして配信し、レプリカはそれを適用する（ADR-0044）。

pub mod saga;
pub mod workers;

pub use penumbra_core::approval::{
    AcceptancePolicy, ApprovalLimits, ApprovalProof, ApprovalRecord, ApprovalRequirement,
    ApproverKind, LimitBreach, PolicyEvaluationRecord, PolicyVerdict,
};
pub use saga::{CommitStepOutcome, SagaCoordinator, SagaParticipant, StagedStepOutcome};

use crate::workers::McpReadView;
use arc_swap::ArcSwap;
use penumbra_capability::attestation::{
    ApprovalAttestation, ApprovalChallenge, ApprovalSigner, DeviceRegistry,
};
use penumbra_capability::env::{Clock, Environment, random_uuid};
use penumbra_capability::{
    ACTION_APPROVE_BRANCH, CapabilityAuthority, CapabilityCheckRequest, CapabilityError,
    CapabilityToken, SideEffectLevel,
};
use penumbra_core::conflict::{LocalStamp, MergeReport, StampedAction, resolve_concurrent};
use penumbra_core::core_types::{HlcTimestamp, Revision, StateDiff, StateDomain};
use penumbra_core::history::{CommitMeta, CommitOrigin, Provenance};
use penumbra_core::ledger::{BranchDecision, DecisionEntry};
use penumbra_core::merkle::MerkleIndex;
use penumbra_core::replication::{
    MainChange, ReplicaApply, ReplicaSnapshot, ReplicationDelta, StoreRole,
};
use penumbra_core::risk::{RiskDecision, RiskEvalContext, RiskEvaluator, RiskPolicy};
use penumbra_core::runtime_model::{
    BranchId, BranchStatus, DispatchOutcome, EffectId, Origin, PendingEffect, ShadowBranch,
    Snapshot, StoreError, StoreEvent,
};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

/// 複製ログのバックログ容量（ADR-0062）。超えたぶんは古い方から破棄し、
/// 範囲を外れたレプリカはスナップショットで再同期する。
const REPLICATION_BACKLOG_CAPACITY: usize = 1024;

/// 承認済み `Effect` を非同期ワーカープール上で実行するランタイム側の契約。
///
/// 純粋な `StateDomain`（`penumbra_core`）から非同期実行だけを分離したもの（ADR-0030）。
/// `OsCoreStore` を起動するドメインは両方を実装する。
///
/// Effect の実行に必要な外部資源（ストレージなどの Capability）は、グローバルや
/// アンビエントな OS 資源からではなく、起動時に渡す実行コンテキスト（`Context`）から取る
/// （ADR-0049）。何も要らないドメインは `type Context = ();` とする。
pub trait EffectExecutor: StateDomain {
    /// Effect の実行コンテキスト。`OsCoreStore::spawn_with_context` で渡し、
    /// 渡さない起動関数では `Default` の値（資源を何も持たない状態）を使う。
    type Context: Default + Send + Sync + 'static;

    /// 承認済みの `Effect` を非同期ワーカープール上で実行する。
    /// `cancel` がキャンセルされたら速やかに中断して `Err` を返すこと。
    fn execute_effect(
        ctx: Arc<Self::Context>,
        effect: Self::Effect,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<Self::EffectResult, String>> + Send>>;
}

/// 統一 MPSC イベントキューに投入される型付きメッセージ（Envelope）。
pub enum Envelope<D: StateDomain> {
    DispatchAction {
        origin: Origin,
        action: D::Action,
        reply: oneshot::Sender<Result<DispatchOutcome<D>, StoreError>>,
    },
    ApproveBranch {
        branch_id: BranchId,
        /// 承認時点のリビジョン検証を行う場合は指定可能。
        expected_base_revision: Option<Revision>,
        /// 型付き承認証明（人間のデバイス署名または監視エージェントの Capability＋方針評価）。
        proof: ApprovalProof,
        reply: oneshot::Sender<Result<DispatchOutcome<D>, StoreError>>,
    },
    /// 承認者が署名すべき `ApprovalChallenge` を要求する。署名不要なブランチでは `None`。
    ApprovalChallenge {
        approver_user_id: String,
        branch_id: BranchId,
        reply: oneshot::Sender<Result<Option<ApprovalChallenge>, StoreError>>,
    },
    RejectBranch {
        user_id: String,
        branch_id: BranchId,
        reply: oneshot::Sender<Result<DispatchOutcome<D>, StoreError>>,
    },
    CancelEffect {
        effect_id: EffectId,
        reply: oneshot::Sender<Result<DispatchOutcome<D>, StoreError>>,
    },
    /// 現在の作業状態をコミットとして封印する（人間の明示的コミット、`feat/vfs-history`）。
    CommitHistory {
        origin: Origin,
        message: Option<String>,
        reply: oneshot::Sender<Result<DispatchOutcome<D>, StoreError>>,
    },
    /// 過去のコミットを復元する新しいコミットを作る（巻き戻し、履歴は書き換えない）。
    RestoreHistory {
        origin: Origin,
        target_id: String,
        message: Option<String>,
        reply: oneshot::Sender<Result<DispatchOutcome<D>, StoreError>>,
    },
    /// プライマリの複製ログを 1 件適用する（レプリカのみ）。
    ApplyReplication {
        delta: Box<ReplicationDelta<D>>,
        reply: oneshot::Sender<Result<ReplicaApply, StoreError>>,
    },
    /// Main 全体をスナップショットで置き換える（レプリカの初期化・再同期）。
    ResetReplica {
        snapshot: Box<ReplicaSnapshot<D>>,
        reply: oneshot::Sender<Result<(), StoreError>>,
    },
    /// 接続切れの間にクラウドへ溜まった HLC 付き Action 群を、HLC 競合解決を通して
    /// Main へ適用する（`feat/merkle-hlc-sync`、ADR-0062）。
    MergeRemote {
        remote: Vec<StampedAction<D>>,
        base_revision: Revision,
        reply: oneshot::Sender<Result<MergeReport<D>, StoreError>>,
    },
    /// 非同期 Effect ワーカーからの完了通知（内部メッセージ）。
    InternalEffectCompleted {
        effect_id: EffectId,
        result: Result<D::EffectResult, String>,
    },
    Shutdown,
}

impl<D: StateDomain> std::fmt::Debug for Envelope<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DispatchAction { origin, action, .. } => f
                .debug_struct("DispatchAction")
                .field("origin", origin)
                .field("action", action)
                .finish_non_exhaustive(),
            Self::ApproveBranch {
                branch_id,
                expected_base_revision,
                proof,
                ..
            } => f
                .debug_struct("ApproveBranch")
                .field("branch_id", branch_id)
                .field("expected_base_revision", expected_base_revision)
                .field("proof", proof)
                .finish_non_exhaustive(),
            Self::ApprovalChallenge {
                approver_user_id,
                branch_id,
                ..
            } => f
                .debug_struct("ApprovalChallenge")
                .field("approver_user_id", approver_user_id)
                .field("branch_id", branch_id)
                .finish_non_exhaustive(),
            Self::RejectBranch {
                user_id, branch_id, ..
            } => f
                .debug_struct("RejectBranch")
                .field("user_id", user_id)
                .field("branch_id", branch_id)
                .finish_non_exhaustive(),
            Self::CancelEffect { effect_id, .. } => f
                .debug_struct("CancelEffect")
                .field("effect_id", effect_id)
                .finish_non_exhaustive(),
            Self::CommitHistory {
                origin, message, ..
            } => f
                .debug_struct("CommitHistory")
                .field("origin", origin)
                .field("message", message)
                .finish_non_exhaustive(),
            Self::RestoreHistory {
                origin,
                target_id,
                message,
                ..
            } => f
                .debug_struct("RestoreHistory")
                .field("origin", origin)
                .field("target_id", target_id)
                .field("message", message)
                .finish_non_exhaustive(),
            Self::ApplyReplication { delta, .. } => f
                .debug_struct("ApplyReplication")
                .field("delta", delta)
                .finish_non_exhaustive(),
            Self::ResetReplica { snapshot, .. } => f
                .debug_struct("ResetReplica")
                .field("snapshot", snapshot)
                .finish_non_exhaustive(),
            Self::MergeRemote {
                remote,
                base_revision,
                ..
            } => f
                .debug_struct("MergeRemote")
                .field("remote", &remote.len())
                .field("base_revision", base_revision)
                .finish_non_exhaustive(),
            Self::InternalEffectCompleted { effect_id, result } => f
                .debug_struct("InternalEffectCompleted")
                .field("effect_id", effect_id)
                .field("result", result)
                .finish(),
            Self::Shutdown => f.write_str("Shutdown"),
        }
    }
}

/// 外部サブシステム（UI / MCP ルーター / Wasm ホスト関数）から
/// `OsCoreStore` へ操作を送信し、ロックフリー読取ビューを取得するためのハンドル。
pub struct StoreHandle<D: StateDomain> {
    /// MCP 読取ビューがトークンの期限判定に使う時計（Authority の `Environment` と同じもの）。
    clock: Arc<dyn Clock>,
    tx: mpsc::Sender<Envelope<D>>,
    published: Arc<ArcSwap<Snapshot<D>>>,
    events_tx: broadcast::Sender<StoreEvent>,
    replication_tx: broadcast::Sender<Arc<ReplicationDelta<D>>>,
    /// 複製ログの有界バックログ（取りこぼしたレプリカの増分追いつき用、ADR-0062）。
    backlog: Arc<Mutex<VecDeque<Arc<ReplicationDelta<D>>>>>,
}

impl<D: StateDomain> std::fmt::Debug for StoreHandle<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreHandle")
            .field("domain", &D::domain_name())
            .finish_non_exhaustive()
    }
}

impl<D: StateDomain> Clone for StoreHandle<D> {
    fn clone(&self) -> Self {
        Self {
            clock: self.clock.clone(),
            tx: self.tx.clone(),
            published: self.published.clone(),
            events_tx: self.events_tx.clone(),
            replication_tx: self.replication_tx.clone(),
            backlog: self.backlog.clone(),
        }
    }
}

impl<D: StateDomain> StoreHandle<D> {
    pub fn read_view(&self) -> McpReadView<D> {
        McpReadView::new(self.published.clone(), self.clock.clone())
    }

    pub fn snapshot(&self) -> Arc<Snapshot<D>> {
        self.published.load_full()
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<StoreEvent> {
        self.events_tx.subscribe()
    }

    /// プライマリの Main 変更ログ（`ReplicationDelta`）を購読する（ADR-0044）。
    ///
    /// 購読者がいる間、プライマリは各エントリに状態ダイジェストを付ける。受信側が遅れて
    /// `Lagged` になった場合は `replication_snapshot` から取り直す。
    pub fn subscribe_replication(&self) -> broadcast::Receiver<Arc<ReplicationDelta<D>>> {
        self.replication_tx.subscribe()
    }

    /// 現在の Main 全体のスナップショット（レプリカの初期化用）。ロックフリーに取得する。
    ///
    /// 取りこぼしを防ぐには、先に `subscribe_replication` してからこれを呼ぶ。スナップショットより
    /// 古いログはレプリカ側で `AlreadyApplied` として無視される。
    pub fn replication_snapshot(&self) -> ReplicaSnapshot<D> {
        let snap = self.published.load_full();
        ReplicaSnapshot {
            revision: snap.revision,
            hlc: snap.hlc,
            state: snap.main_state.clone(),
            state_digest: state_digest::<D>(&snap.main_state),
            merkle_root: Some(merkle_root_of::<D>(&snap.main_state)),
        }
    }

    /// 現在の Main 状態の Merkle 索引（`feat/merkle-hlc-sync`、ADR-0062）。
    ///
    /// 同期層はレプリカ側の索引との [`MerkleIndex::diff`] で「転送すべき差分」を決め、
    /// 包含証明（[`penumbra_core::merkle::MerkleProof`]）で検証できる。
    pub fn merkle_index(&self) -> MerkleIndex {
        let snap = self.published.load_full();
        MerkleIndex::build(D::merkle_leaves(&snap.main_state))
    }

    /// `after` 以降の複製ログの有界バックログ（取りこぼし後の増分追いつき、ADR-0062）。
    ///
    /// `after` がバックログの範囲を外れているときは先頭が `after.next()` から始まらない
    /// 部分リストが返るため、呼び出し側（同期層）は先頭の `prev_revision` を確認し、
    /// 繋がっていない場合は `replication_snapshot` にフォールバックすること。
    pub fn replication_backlog_since(&self, after: Revision) -> Vec<Arc<ReplicationDelta<D>>> {
        self.backlog
            .lock()
            .map(|b| b.iter().filter(|d| d.revision > after).cloned().collect())
            .unwrap_or_default()
    }

    /// 接続切れの間にクラウドへ溜まった HLC 付き Action 群を、HLC 競合解決を通して
    /// Main へ適用する（`feat/merkle-hlc-sync`、ADR-0062）。
    ///
    /// `base_revision` はクラウドが最後に見た Main のリビジョン（共通祖先）。
    /// プライマリ側のその後の操作はバックログから取り出して競合判定に使う。
    /// `Irreversible` なリモート操作は一切適用されず、`MergeReport::escalated` として
    /// 人間の承認へ回される（不変条件 4）。
    ///
    /// # Errors
    /// レプリカでの呼び出し（`ReadOnlyReplica`）、または共通祖先がバックログの
    /// 範囲を外れている場合（`ReplicationGap`。スナップショット再同期が必要）。
    pub async fn merge_remote_actions(
        &self,
        remote: Vec<StampedAction<D>>,
        base_revision: Revision,
    ) -> Result<MergeReport<D>, StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(Envelope::MergeRemote {
                remote,
                base_revision,
                reply: reply_tx,
            })
            .await
            .map_err(|_| StoreError::StoreClosed)?;
        reply_rx.await.map_err(|_| StoreError::StoreClosed)?
    }

    /// 複製ログを 1 件適用する（レプリカのみ）。
    ///
    /// # Errors
    /// プライマリへの適用（`NotAReplica`）、リビジョンの欠落（`ReplicationGap`）、
    /// 適用結果のダイジェスト不一致（`ReplicationDiverged`。この場合 Main は変わらない）。
    pub async fn apply_replication(
        &self,
        delta: ReplicationDelta<D>,
    ) -> Result<ReplicaApply, StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(Envelope::ApplyReplication {
                delta: Box::new(delta),
                reply: reply_tx,
            })
            .await
            .map_err(|_| StoreError::StoreClosed)?;
        reply_rx.await.map_err(|_| StoreError::StoreClosed)?
    }

    /// Main をスナップショットで置き換える（レプリカのみ）。
    ///
    /// # Errors
    /// プライマリへの適用（`NotAReplica`）、またはスナップショットのダイジェスト不一致。
    pub async fn reset_replica(&self, snapshot: ReplicaSnapshot<D>) -> Result<(), StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(Envelope::ResetReplica {
                snapshot: Box::new(snapshot),
                reply: reply_tx,
            })
            .await
            .map_err(|_| StoreError::StoreClosed)?;
        reply_rx.await.map_err(|_| StoreError::StoreClosed)?
    }

    /// 人間からの操作をディスパッチする（原則として即座に Main へ適用）。
    pub async fn dispatch_human(
        &self,
        user_id: impl Into<String>,
        action: D::Action,
    ) -> Result<DispatchOutcome<D>, StoreError> {
        self.dispatch(
            Origin::Human {
                user_id: user_id.into(),
            },
            action,
        )
        .await
    }

    /// AI エージェントからの操作を `CapabilityToken` 付きでディスパッチする。
    pub async fn dispatch_agent(
        &self,
        agent_id: impl Into<String>,
        token: CapabilityToken,
        branch_id: Option<BranchId>,
        action: D::Action,
    ) -> Result<DispatchOutcome<D>, StoreError> {
        self.dispatch(
            Origin::Agent {
                agent_id: agent_id.into(),
                token: Box::new(token),
                branch_id,
            },
            action,
        )
        .await
    }

    pub async fn dispatch(
        &self,
        origin: Origin,
        action: D::Action,
    ) -> Result<DispatchOutcome<D>, StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(Envelope::DispatchAction {
                origin,
                action,
                reply: reply_tx,
            })
            .await
            .map_err(|_| StoreError::StoreClosed)?;
        reply_rx.await.map_err(|_| StoreError::StoreClosed)?
    }

    /// Secure Chrome 経由で人間が `ShadowBranch` を承認し、Main へ原子的にコミット＋Effect発火を行う。
    ///
    /// 署名を伴わないため、`Irreversible` な Effect を含むブランチは
    /// `StoreError::AttestationRequired` で拒否される（`approve_branch_with_signer` を使う）。
    pub async fn approve_branch(
        &self,
        approver_user_id: impl Into<String>,
        branch_id: BranchId,
        expected_base_revision: Option<Revision>,
    ) -> Result<DispatchOutcome<D>, StoreError> {
        self.approve_branch_attested(approver_user_id, branch_id, expected_base_revision, None)
            .await
    }

    /// 署名付きで `ShadowBranch` を承認する（ADR-0041）。
    pub async fn approve_branch_attested(
        &self,
        approver_user_id: impl Into<String>,
        branch_id: BranchId,
        expected_base_revision: Option<Revision>,
        attestation: Option<ApprovalAttestation>,
    ) -> Result<DispatchOutcome<D>, StoreError> {
        self.approve_branch_with_proof(
            branch_id,
            expected_base_revision,
            ApprovalProof::Human {
                user_id: approver_user_id.into(),
                attestation,
            },
        )
        .await
    }

    /// 型付きの [`ApprovalProof`]（人間または監視エージェント）で `ShadowBranch` を承認する（ADR-0086）。
    pub async fn approve_branch_with_proof(
        &self,
        branch_id: BranchId,
        expected_base_revision: Option<Revision>,
        proof: ApprovalProof,
    ) -> Result<DispatchOutcome<D>, StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(Envelope::ApproveBranch {
                branch_id,
                expected_base_revision,
                proof,
                reply: reply_tx,
            })
            .await
            .map_err(|_| StoreError::StoreClosed)?;
        reply_rx.await.map_err(|_| StoreError::StoreClosed)?
    }

    /// 監視エージェントの承認 Capability と方針評価レコードで `Reversible` な `ShadowBranch` を承認する（ADR-0086）。
    pub async fn approve_branch_as_agent(
        &self,
        agent_id: impl Into<String>,
        token: CapabilityToken,
        branch_id: BranchId,
        expected_base_revision: Option<Revision>,
        policy_evaluation: PolicyEvaluationRecord,
    ) -> Result<DispatchOutcome<D>, StoreError> {
        self.approve_branch_with_proof(
            branch_id,
            expected_base_revision,
            ApprovalProof::Agent {
                agent_id: agent_id.into(),
                token: Box::new(token),
                policy_evaluation,
            },
        )
        .await
    }

    /// 承認者が署名すべき challenge を取得する。署名不要（`Irreversible` な Effect を
    /// 含まない）ブランチでは `None`。同じブランチには同じ nonce が返る。
    pub async fn approval_challenge(
        &self,
        approver_user_id: impl Into<String>,
        branch_id: BranchId,
    ) -> Result<Option<ApprovalChallenge>, StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(Envelope::ApprovalChallenge {
                approver_user_id: approver_user_id.into(),
                branch_id,
                reply: reply_tx,
            })
            .await
            .map_err(|_| StoreError::StoreClosed)?;
        reply_rx.await.map_err(|_| StoreError::StoreClosed)?
    }

    /// challenge の取得 → `signer` による署名 → 承認を一度に行う。
    /// 署名不要なブランチでは署名せずに承認する。
    ///
    /// ハードウェア署名器の `sign` は本人確認が終わるまでブロックしうる。
    pub async fn approve_branch_with_signer(
        &self,
        approver_user_id: impl Into<String>,
        branch_id: BranchId,
        expected_base_revision: Option<Revision>,
        signer: &dyn ApprovalSigner,
    ) -> Result<DispatchOutcome<D>, StoreError> {
        let approver_user_id = approver_user_id.into();
        let attestation = match self
            .approval_challenge(approver_user_id.clone(), branch_id)
            .await?
        {
            Some(challenge) => Some(
                signer
                    .sign(&challenge)
                    .map_err(|e| StoreError::AttestationRejected(e.to_string()))?,
            ),
            None => None,
        };
        self.approve_branch_attested(
            approver_user_id,
            branch_id,
            expected_base_revision,
            attestation,
        )
        .await
    }

    /// 人間が `ShadowBranch` を却下し、ゼロコストでロールバックする。
    pub async fn reject_branch(
        &self,
        user_id: impl Into<String>,
        branch_id: BranchId,
    ) -> Result<DispatchOutcome<D>, StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(Envelope::RejectBranch {
                user_id: user_id.into(),
                branch_id,
                reply: reply_tx,
            })
            .await
            .map_err(|_| StoreError::StoreClosed)?;
        reply_rx.await.map_err(|_| StoreError::StoreClosed)?
    }

    /// 実行中の非同期 Effect を `CancellationToken` で即時中断する。
    pub async fn cancel_effect(
        &self,
        effect_id: EffectId,
    ) -> Result<DispatchOutcome<D>, StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(Envelope::CancelEffect {
                effect_id,
                reply: reply_tx,
            })
            .await
            .map_err(|_| StoreError::StoreClosed)?;
        reply_rx.await.map_err(|_| StoreError::StoreClosed)?
    }

    /// 人間の直接編集を溜めた作業状態を、明示的なコミット操作で確定する（`feat/vfs-history`、ADR-0081）。
    ///
    /// 履歴を持たないドメインでは `StoreError::HistoryError` を返す。
    pub async fn commit_history(
        &self,
        user_id: impl Into<String>,
        message: Option<String>,
    ) -> Result<DispatchOutcome<D>, StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(Envelope::CommitHistory {
                origin: Origin::Human {
                    user_id: user_id.into(),
                },
                message,
                reply: reply_tx,
            })
            .await
            .map_err(|_| StoreError::StoreClosed)?;
        reply_rx.await.map_err(|_| StoreError::StoreClosed)?
    }

    /// 過去のコミットを復元する新しいコミットを作る（巻き戻し。履歴は書き換えない）。
    ///
    /// `target_id` はドメインが定めるコミット識別子（VFS では 64 桁の 16 進）。
    pub async fn restore_history(
        &self,
        user_id: impl Into<String>,
        target_id: impl Into<String>,
        message: Option<String>,
    ) -> Result<DispatchOutcome<D>, StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(Envelope::RestoreHistory {
                origin: Origin::Human {
                    user_id: user_id.into(),
                },
                target_id: target_id.into(),
                message,
                reply: reply_tx,
            })
            .await
            .map_err(|_| StoreError::StoreClosed)?;
        reply_rx.await.map_err(|_| StoreError::StoreClosed)?
    }

    /// イベントループへシャットダウンを通知する。
    pub async fn shutdown(&self) {
        let _ = self.tx.send(Envelope::Shutdown).await;
    }
}

/// `OsCoreStore` の起動設定。
#[derive(Debug, Clone, Default)]
pub struct StoreConfig {
    /// 動的リスクエスカレーション＆承認ポリシー（ADR-0009）。
    pub risk_policy: RiskPolicy,
    /// `Irreversible` な Effect の承認に使える署名デバイス（ADR-0041）。
    /// 空なら `Irreversible` な Effect は一切コミットできない。
    pub approval_devices: DeviceRegistry,
    /// プライマリ（既定）か読み取り専用レプリカか（ADR-0044）。
    pub role: StoreRole,
    /// 誰の承認でブランチをコミットできるかの受け付け方針（ADR-0088）。
    pub acceptance_policy: AcceptancePolicy,
}

/// 監視エージェントが最初に承認した記録。人間の承認を待つ間、ストアが保持する（ADR-0088）。
#[derive(Debug, Clone)]
struct CoApproval {
    /// エージェントが評価した時点のブランチ状態。変わっていれば無効。
    inputs_digest: [u8; 32],
    record: ApprovalRecord,
}

/// 承認者トークンごとの承認回数と時刻（承認の回数・頻度の上限に使う）。
#[derive(Debug, Clone, Default)]
struct ApprovalUsage {
    total: u32,
    recent_ms: VecDeque<u64>,
}

/// 受け付けた承認が消費するもの。承認が確定してから課金する。
#[derive(Debug, Clone, Copy)]
struct AgentCharge {
    token_id: Uuid,
    next_budget: u32,
    inputs_digest: [u8; 32],
}

/// `verify_approval_proof` の結果。
struct VerifiedApproval {
    /// 来歴に残す承認記録（承認した順）。
    records: Vec<ApprovalRecord>,
    charge: Option<AgentCharge>,
    /// 受け付け方針が人間の承認も要するため、まだコミットしない。
    awaiting_human: bool,
}

/// 第3層 OSコアランタイムの中核：単一イベントループによる決定論的状態管理ストア。
/// - 状態変更（Write）を単一ループで直列化しロック競合を排除
/// - 読み取り（Read）は `ArcSwap` で全スレッドへロックフリー公開
/// - AI の操作は Capability 検証のうえ `ShadowBranch` へ隔離し、人間操作時に自動リベース
pub struct OsCoreStore<D: EffectExecutor> {
    authority: Arc<CapabilityAuthority>,
    /// Effect の実行コンテキスト（許可された外部資源、ADR-0049）。
    effect_context: Arc<D::Context>,
    /// 注入された時計と乱数源（HLC・トークン検証・ID・nonce、ADR-0048）。
    env: Environment,
    revision: Revision,
    hlc: HlcTimestamp,
    main_state: D::State,
    main_computed: D::Computed,
    shadow_branches: imbl::OrdMap<BranchId, Box<ShadowBranch<D>>>,
    /// トークンIDごとの累計消費済み副作用予算。
    token_budget_used: HashMap<Uuid, u32>,
    /// 動的リスクエスカレーション＆承認ポリシー。
    risk_policy: RiskPolicy,
    /// 承認署名デバイスの登録簿（起動時に固定）。
    approval_devices: DeviceRegistry,
    /// 承認待ちブランチごとに発行した challenge の nonce。
    approval_nonces: HashMap<BranchId, Uuid>,
    /// 誰の承認でコミットできるかの受け付け方針（ADR-0088）。
    acceptance_policy: AcceptancePolicy,
    /// 人間の承認を待っているエージェントの承認。
    co_approvals: HashMap<BranchId, CoApproval>,
    /// 承認者トークンごとの承認回数・時刻。
    approval_usage: HashMap<Uuid, ApprovalUsage>,
    /// プライマリかレプリカか。
    role: StoreRole,
    /// Main 変更ログの配信チャネル（ADR-0044）。
    replication_tx: broadcast::Sender<Arc<ReplicationDelta<D>>>,
    /// 複製ログの有界バックログ（ADR-0062）。購読者の有無にかかわらず記録し、
    /// 取りこぼしたレプリカの増分追いつき（`replication_backlog_since`）に使う。
    backlog: Arc<Mutex<VecDeque<Arc<ReplicationDelta<D>>>>>,
    /// 実行中の非同期 Effect タスクに対するキャンセルトークン。
    running_effects: HashMap<EffectId, CancellationToken>,
    /// 統一 MPSC チャネル受信側。
    rx: mpsc::Receiver<Envelope<D>>,
    /// 非同期 Effect ワーカーが結果を戻すための内部送信側。
    self_tx: mpsc::Sender<Envelope<D>>,
    /// ロックフリー公開用スナップショット。
    published: Arc<ArcSwap<Snapshot<D>>>,
    /// 監査・UI 通知ブロードキャストチャネル。
    events_tx: broadcast::Sender<StoreEvent>,
}

impl<D: EffectExecutor> std::fmt::Debug for OsCoreStore<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OsCoreStore")
            .field("domain", &D::domain_name())
            .field("revision", &self.revision)
            .field("active_branches", &self.shadow_branches.len())
            .finish_non_exhaustive()
    }
}

impl<D: EffectExecutor> OsCoreStore<D> {
    /// デフォルトの `RiskPolicy` で新しい `OsCoreStore` を起動し、ハンドルとバックグラウンド実行タスクを返す。
    pub fn spawn(
        authority: Arc<CapabilityAuthority>,
        node_id: u32,
        queue_capacity: usize,
    ) -> (StoreHandle<D>, JoinHandle<()>) {
        Self::spawn_with_policy(authority, node_id, queue_capacity, RiskPolicy::default())
    }

    /// 指定した `RiskPolicy` を適用して新しい `OsCoreStore` を起動する。
    /// 署名デバイスは登録しないため、`Irreversible` な Effect はコミットできない。
    pub fn spawn_with_policy(
        authority: Arc<CapabilityAuthority>,
        node_id: u32,
        queue_capacity: usize,
        risk_policy: RiskPolicy,
    ) -> (StoreHandle<D>, JoinHandle<()>) {
        Self::spawn_with_config(
            authority,
            node_id,
            queue_capacity,
            StoreConfig {
                risk_policy,
                ..StoreConfig::default()
            },
        )
    }

    /// `StoreConfig` を適用して新しい `OsCoreStore` を起動する。
    /// Effect の実行コンテキストは `D::Context::default()`（外部資源なし）。
    pub fn spawn_with_config(
        authority: Arc<CapabilityAuthority>,
        node_id: u32,
        queue_capacity: usize,
        config: StoreConfig,
    ) -> (StoreHandle<D>, JoinHandle<()>) {
        Self::spawn_with_context(
            authority,
            node_id,
            queue_capacity,
            config,
            D::Context::default(),
        )
    }

    /// `StoreConfig` と Effect の実行コンテキスト（許可する外部資源）を渡して起動する（ADR-0049）。
    pub fn spawn_with_context(
        authority: Arc<CapabilityAuthority>,
        node_id: u32,
        queue_capacity: usize,
        config: StoreConfig,
        context: D::Context,
    ) -> (StoreHandle<D>, JoinHandle<()>) {
        let StoreConfig {
            risk_policy,
            approval_devices,
            role,
            acceptance_policy,
        } = config;
        let (replication_tx, _) = broadcast::channel(1024);
        let (tx, rx) = mpsc::channel(queue_capacity.max(64));
        let (events_tx, _) = broadcast::channel(256);
        let backlog = Arc::new(Mutex::new(VecDeque::new()));

        let main_state = D::initial_state();
        let main_computed = D::compute(&main_state);
        let revision = Revision(0);
        // 時計と乱数源は信頼の起点である Authority と共有する（ADR-0048）
        let env = authority.environment().clone();
        let hlc = HlcTimestamp::new(node_id, env.now_ms());

        let initial_snapshot = Arc::new(Snapshot {
            revision,
            hlc,
            main_state: main_state.clone(),
            main_computed: main_computed.clone(),
            shadow_branches: imbl::OrdMap::new(),
        });
        let published = Arc::new(ArcSwap::from(initial_snapshot));

        let handle = StoreHandle {
            clock: env.clock.clone(),
            tx: tx.clone(),
            published: published.clone(),
            events_tx: events_tx.clone(),
            replication_tx: replication_tx.clone(),
            backlog: backlog.clone(),
        };

        let store = Self {
            authority,
            effect_context: Arc::new(context),
            env,
            revision,
            hlc,
            main_state,
            main_computed,
            shadow_branches: imbl::OrdMap::new(),
            token_budget_used: HashMap::new(),
            risk_policy,
            approval_devices,
            approval_nonces: HashMap::new(),
            acceptance_policy,
            co_approvals: HashMap::new(),
            approval_usage: HashMap::new(),
            role,
            replication_tx,
            backlog,
            running_effects: HashMap::new(),
            rx,
            self_tx: tx,
            published,
            events_tx,
        };

        let join_handle = tokio::spawn(async move {
            store.run_event_loop().await;
        });

        (handle, join_handle)
    }

    async fn run_event_loop(mut self) {
        info!(domain = D::domain_name(), "OsCoreStore event loop started");
        while let Some(envelope) = self.rx.recv().await {
            match envelope {
                Envelope::DispatchAction {
                    origin,
                    action,
                    reply,
                } => {
                    let result = self.handle_dispatch(origin, action);
                    let _ = reply.send(result);
                }
                Envelope::ApproveBranch {
                    branch_id,
                    expected_base_revision,
                    proof,
                    reply,
                } => {
                    let result = self.handle_approve(branch_id, expected_base_revision, &proof);
                    let _ = reply.send(result);
                }
                Envelope::ApprovalChallenge {
                    approver_user_id,
                    branch_id,
                    reply,
                } => {
                    let result = self.handle_approval_challenge(&approver_user_id, branch_id);
                    let _ = reply.send(result);
                }
                Envelope::RejectBranch {
                    user_id,
                    branch_id,
                    reply,
                } => {
                    let result = self.handle_reject(&user_id, branch_id);
                    let _ = reply.send(result);
                }
                Envelope::CancelEffect { effect_id, reply } => {
                    if self.role == StoreRole::Replica {
                        let _ = reply.send(Err(StoreError::ReadOnlyReplica));
                        continue;
                    }
                    let was_running = if let Some(cancel) = self.running_effects.remove(&effect_id)
                    {
                        cancel.cancel();
                        true
                    } else {
                        false
                    };
                    let _ = reply.send(Ok(DispatchOutcome::EffectCancelled {
                        effect_id,
                        was_running,
                    }));
                }
                Envelope::CommitHistory {
                    origin,
                    message,
                    reply,
                } => {
                    let result = self.handle_commit_history(&origin, message);
                    let _ = reply.send(result);
                }
                Envelope::RestoreHistory {
                    origin,
                    target_id,
                    message,
                    reply,
                } => {
                    let result = self.handle_restore_history(&origin, target_id, message);
                    let _ = reply.send(result);
                }
                Envelope::ApplyReplication { delta, reply } => {
                    let _ = reply.send(self.handle_apply_replication(*delta));
                }
                Envelope::ResetReplica { snapshot, reply } => {
                    let _ = reply.send(self.handle_reset_replica(*snapshot));
                }
                Envelope::MergeRemote {
                    remote,
                    base_revision,
                    reply,
                } => {
                    let result = self.handle_merge_remote(remote, base_revision);
                    let _ = reply.send(result);
                }
                Envelope::InternalEffectCompleted { effect_id, result } => {
                    self.handle_effect_completed(effect_id, result);
                }
                Envelope::Shutdown => {
                    info!(domain = D::domain_name(), "OsCoreStore shutting down");
                    for (_, cancel) in self.running_effects.drain() {
                        cancel.cancel();
                    }
                    break;
                }
            }
        }
    }

    fn handle_dispatch(
        &mut self,
        origin: Origin,
        action: D::Action,
    ) -> Result<DispatchOutcome<D>, StoreError> {
        self.ensure_primary()?;
        let meta = D::action_meta(&action);

        match origin {
            Origin::Human { user_id } => self.handle_human_action(&user_id, &action, meta),
            Origin::System => self.handle_human_action("system", &action, meta),
            Origin::Agent {
                agent_id,
                token,
                branch_id,
            } => self.handle_agent_action(agent_id, &token, branch_id, action, meta),
        }
    }

    fn handle_human_action(
        &mut self,
        user_id: &str,
        action: &D::Action,
        meta: penumbra_core::core_types::ActionMeta,
    ) -> Result<DispatchOutcome<D>, StoreError> {
        D::check_guard(&self.main_state, &self.main_computed, action)
            .map_err(StoreError::GuardFailed)?;

        let out = D::transition(&self.main_state, action);

        if meta.side_effect == SideEffectLevel::ReadOnly {
            return Ok(DispatchOutcome::ReadOnly {
                revision: self.revision,
                value: out.read_result.unwrap_or(serde_json::Value::Null),
            });
        }

        // Main 状態を更新（構造共有のため低コスト）
        let prev_revision = self.revision;
        self.main_state = out.new_state;
        self.main_computed = D::compute(&self.main_state);
        self.revision = self.revision.next();
        self.hlc.tick(self.env.now_ms());
        self.emit_replication(
            prev_revision,
            MainChange::Action {
                origin: user_id.to_string(),
                action: action.clone(),
            },
        );

        let dispatched_effect = out
            .pending_effect
            .map(|effect| self.spawn_effect_worker(effect));

        // 承認待ち・作業中の全 ShadowBranch に対して自動リベース（Auto-Rebase）を実行
        self.auto_rebase_all();

        self.publish_snapshot();
        let _ = self.events_tx.send(StoreEvent::StateCommitted {
            revision: self.revision,
            origin_label: format!("Human:{user_id}"),
            action_name: meta.name,
        });

        Ok(DispatchOutcome::CommittedToMain {
            revision: self.revision,
            dispatched_effect,
        })
    }

    fn handle_agent_action(
        &mut self,
        agent_id: String,
        token: &CapabilityToken,
        requested_branch: Option<BranchId>,
        action: D::Action,
        meta: penumbra_core::core_types::ActionMeta,
    ) -> Result<DispatchOutcome<D>, StoreError> {
        // 1. CapabilityToken の暗号署名・期限・スコープ・副作用上限・予算を厳格検証
        let used_budget = *self.token_budget_used.get(&token.id).unwrap_or(&0);
        let req = CapabilityCheckRequest {
            caller_subject: &agent_id,
            action: &meta.name,
            resource: &meta.resource,
            side_effect: meta.side_effect,
            cost: meta.cost,
            used_budget,
            now_ms: self.env.now_ms(),
        };
        let grant = self.authority.verify(token, &req)?;

        // 2. ReadOnly 操作は状態変更・分岐作成なしで即座に実行
        if meta.side_effect == SideEffectLevel::ReadOnly {
            let (state_ref, computed_ref) =
                match requested_branch.and_then(|id| self.shadow_branches.get(&id)) {
                    Some(branch) => (&branch.draft_state, &branch.draft_computed),
                    None => (&self.main_state, &self.main_computed),
                };
            D::check_guard(state_ref, computed_ref, &action).map_err(StoreError::GuardFailed)?;
            let out = D::transition(state_ref, &action);
            return Ok(DispatchOutcome::ReadOnly {
                revision: self.revision,
                value: out.read_result.unwrap_or(serde_json::Value::Null),
            });
        }

        // 3. ShadowBranch の取得または Main からの O(1) フォーク
        let mut branch = if let Some(bid) = requested_branch {
            let existing = self
                .shadow_branches
                .get(&bid)
                .cloned()
                .ok_or(StoreError::BranchNotFound(bid))?;
            // 書き込めるのは、ブランチを作ったトークン（とその縮小委譲）だけ（ADR-0105）
            if existing.provenance.token_id != Some(token.id) {
                return Err(StoreError::NotBranchOwner(bid));
            }
            if existing.status == BranchStatus::AwaitingApproval {
                return Err(StoreError::BranchFrozen(bid));
            }
            existing
        } else {
            Box::new(ShadowBranch {
                branch_id: BranchId::random(self.env.entropy.as_ref()),
                agent_id: agent_id.clone(),
                contributors: BTreeSet::new(),
                base_revision: self.revision,
                draft_state: self.main_state.clone(),
                draft_computed: self.main_computed.clone(),
                action_log: Vec::new(),
                pending_effect: None,
                escalation: None,
                provenance: Provenance::from_token(token, Some(agent_id.clone())),
                diff: StateDiff::default(),
                status: BranchStatus::Active,
            })
        };

        // 4. `#[guard]` 条件を現在の draft 状態で検証
        D::check_guard(&branch.draft_state, &branch.draft_computed, &action)
            .map_err(StoreError::GuardFailed)?;

        // 5. 純粋遷移を実行（副作用はまだ実行しない）
        let out = D::transition(&branch.draft_state, &action);
        branch.draft_state = out.new_state;
        branch.draft_computed = D::compute(&branch.draft_state);
        branch.diff = D::diff_states(&self.main_state, &branch.draft_state);

        // 6. 動的リスクエスカレーション評価（未知宛先・異常金額・予算消費率・大量差分・機密パス）
        let used_budget_after = used_budget.saturating_add(meta.cost);
        let assessment = RiskEvaluator::evaluate(
            &self.risk_policy,
            &RiskEvalContext {
                action_name: &meta.name,
                resource: &meta.resource,
                side_effect: meta.side_effect,
                base_risk_score: meta.risk_score,
                external_destination: meta.external_destination.as_deref(),
                monetary_amount: meta.monetary_amount,
                used_budget_after,
                max_effect_budget: grant.max_effect_budget,
                diff_entry_count: branch.diff.entries.len(),
            },
        );

        if assessment.decision == RiskDecision::Deny {
            warn!(
                agent = %agent_id,
                action = %meta.name,
                score = assessment.effective_score,
                "Action denied by dynamic risk policy"
            );
            let _ = self.events_tx.send(StoreEvent::RiskDenied {
                agent_id,
                action_name: meta.name,
                risk_score: assessment.effective_score,
                reason: assessment.summary.clone(),
            });
            return Err(StoreError::RiskPolicyDenied {
                score: assessment.effective_score,
                reason: assessment.summary,
            });
        }

        // 予算計上
        *self.token_budget_used.entry(token.id).or_insert(0) = used_budget_after;
        branch.contributors.insert(agent_id.clone());

        let branch_id = branch.branch_id;

        match meta.side_effect {
            SideEffectLevel::ReadOnly => unreachable!(),
            SideEffectLevel::Reversible => {
                branch.action_log.push(action);
                let diff = branch.diff.clone();

                if assessment.decision == RiskDecision::RequireApproval {
                    branch.escalation = Some(assessment.clone());
                    branch.status = BranchStatus::AwaitingApproval;
                    self.shadow_branches.insert(branch_id, branch);
                    self.publish_snapshot();

                    let _ = self.events_tx.send(StoreEvent::ApprovalRequired {
                        branch_id,
                        agent_id,
                        effect_id: None,
                        risk_score: assessment.effective_score,
                        risk_factors: assessment.factors.clone(),
                        summary: meta.summary.clone(),
                        diff: diff.clone(),
                    });

                    Ok(DispatchOutcome::AwaitingApproval {
                        branch_id,
                        effect_id: None,
                        risk_score: assessment.effective_score,
                        risk_factors: assessment.factors,
                        summary: meta.summary,
                        diff,
                        side_effect: SideEffectLevel::Reversible,
                    })
                } else {
                    branch.escalation = None;
                    branch.status = BranchStatus::Active;
                    let base_rev = branch.base_revision;
                    self.shadow_branches.insert(branch_id, branch);
                    self.publish_snapshot();

                    let _ = self.events_tx.send(StoreEvent::ShadowUpdated {
                        branch_id,
                        agent_id,
                        base_revision: base_rev,
                        diff: diff.clone(),
                    });

                    Ok(DispatchOutcome::IsolatedInShadow {
                        branch_id,
                        base_revision: base_rev,
                        diff,
                    })
                }
            }
            SideEffectLevel::Irreversible => {
                let effect_id = EffectId::random(self.env.entropy.as_ref());
                let effect = out.pending_effect.ok_or_else(|| {
                    StoreError::GuardFailed(format!(
                        "irreversible action '{}' did not emit a pending effect",
                        meta.name
                    ))
                })?;

                let pending = PendingEffect {
                    effect_id,
                    trigger_action: action,
                    effect,
                    risk_score: assessment.effective_score,
                    summary: meta.summary.clone(),
                };
                branch.pending_effect = Some(pending);
                branch.escalation = Some(assessment.clone());
                branch.status = BranchStatus::AwaitingApproval;
                let diff = branch.diff.clone();
                self.shadow_branches.insert(branch_id, branch);
                self.publish_snapshot();

                let _ = self.events_tx.send(StoreEvent::ApprovalRequired {
                    branch_id,
                    agent_id,
                    effect_id: Some(effect_id),
                    risk_score: assessment.effective_score,
                    risk_factors: assessment.factors.clone(),
                    summary: meta.summary.clone(),
                    diff: diff.clone(),
                });

                Ok(DispatchOutcome::AwaitingApproval {
                    branch_id,
                    effect_id: Some(effect_id),
                    risk_score: assessment.effective_score,
                    risk_factors: assessment.factors,
                    summary: meta.summary,
                    diff,
                    side_effect: SideEffectLevel::Irreversible,
                })
            }
        }
    }

    fn ensure_primary(&self) -> Result<(), StoreError> {
        match self.role {
            StoreRole::Primary => Ok(()),
            StoreRole::Replica => Err(StoreError::ReadOnlyReplica),
        }
    }

    /// Main の変更を複製ログとして配信する（ADR-0044）。
    ///
    /// 購読者の有無にかかわらず、取りこぼしたレプリカの増分追いつきのため
    /// バックログへも記録する（ADR-0062）。`state_digest` は状態の全体シリアライズを
    /// 必要とするため、購読者がいる間だけ計算して付ける。
    fn emit_replication(&self, prev_revision: Revision, change: MainChange<D>) {
        let has_receivers = self.replication_tx.receiver_count() > 0;
        let delta = Arc::new(ReplicationDelta {
            prev_revision,
            revision: self.revision,
            hlc: self.hlc,
            change,
            state_digest: has_receivers.then(|| state_digest::<D>(&self.main_state)),
        });
        let _ = self.replication_tx.send(Arc::clone(&delta));
        if let Ok(mut backlog) = self.backlog.lock() {
            backlog.push_back(Arc::clone(&delta));
            while backlog.len() > REPLICATION_BACKLOG_CAPACITY {
                backlog.pop_front();
            }
        }
    }

    fn handle_apply_replication(
        &mut self,
        delta: ReplicationDelta<D>,
    ) -> Result<ReplicaApply, StoreError> {
        if self.role != StoreRole::Replica {
            return Err(StoreError::NotAReplica);
        }
        if delta.revision <= self.revision {
            return Ok(ReplicaApply::AlreadyApplied {
                revision: self.revision,
            });
        }
        if delta.prev_revision != self.revision || delta.revision != delta.prev_revision.next() {
            return Err(StoreError::ReplicationGap {
                expected: self.revision,
                received: delta.prev_revision,
            });
        }

        let ReplicationDelta {
            revision,
            hlc,
            change,
            state_digest: expected_digest,
            ..
        } = delta;
        let action_name = match &change {
            MainChange::Action { action, .. } => D::action_meta(action).name,
            MainChange::BranchMerged { .. } => "branch_merged".to_string(),
            MainChange::EffectApplied { .. } => "effect_applied".to_string(),
            MainChange::Commit { .. } => "commit".to_string(),
            MainChange::Restore { .. } => "restore".to_string(),
            MainChange::Decision { .. } => "decision".to_string(),
        };

        // プライマリと同じ純粋遷移を再現する（Effect は起動しない）
        let next_state = match change {
            MainChange::Action { action, .. } => D::transition(&self.main_state, &action).new_state,
            MainChange::BranchMerged { actions, .. } => actions
                .iter()
                .fold(self.main_state.clone(), |state, action| {
                    D::transition(&state, action).new_state
                }),
            MainChange::EffectApplied { result, .. } => {
                D::apply_effect_result(&self.main_state, result)
            }
            MainChange::Commit { meta } => D::seal_commit(&self.main_state, &meta),
            MainChange::Restore { target_id, meta } => {
                D::restore_commit(&self.main_state, &target_id, &meta)
                    .map_err(|_| StoreError::ReplicationDiverged { revision })?
            }
            MainChange::Decision { entry } => D::record_decision(&self.main_state, &entry),
        };
        if let Some(expected) = expected_digest {
            if state_digest::<D>(&next_state) != expected {
                warn!(revision = revision.0, "replica diverged from the primary");
                return Err(StoreError::ReplicationDiverged { revision });
            }
        }

        self.main_state = next_state;
        self.main_computed = D::compute(&self.main_state);
        self.revision = revision;
        self.hlc.merge(hlc, self.env.now_ms());
        self.publish_snapshot();
        let _ = self.events_tx.send(StoreEvent::StateCommitted {
            revision: self.revision,
            origin_label: "Replica".to_string(),
            action_name,
        });
        Ok(ReplicaApply::Applied {
            revision: self.revision,
        })
    }

    fn handle_reset_replica(&mut self, snapshot: ReplicaSnapshot<D>) -> Result<(), StoreError> {
        if self.role != StoreRole::Replica {
            return Err(StoreError::NotAReplica);
        }
        if state_digest::<D>(&snapshot.state) != snapshot.state_digest {
            return Err(StoreError::ReplicationDiverged {
                revision: snapshot.revision,
            });
        }
        // Merkle ルートの検証（ADR-0062）：シリアライズから外れたフィールド（VFS の blob など）
        // も葉に含むため、`state_digest` では検出できない改ざん・欠落をここで検出する。
        if let Some(expected_root) = snapshot.merkle_root {
            if merkle_root_of::<D>(&snapshot.state) != expected_root {
                warn!(
                    revision = snapshot.revision.0,
                    "replica snapshot failed the Merkle root check"
                );
                return Err(StoreError::ReplicationDiverged {
                    revision: snapshot.revision,
                });
            }
        }
        self.main_state = snapshot.state;
        self.main_computed = D::compute(&self.main_state);
        self.revision = snapshot.revision;
        self.hlc.merge(snapshot.hlc, self.env.now_ms());
        self.publish_snapshot();
        info!(revision = self.revision.0, "replica reset from snapshot");
        Ok(())
    }

    /// 接続切れの間にクラウドへ溜まった HLC 付き Action 群を競合解決して Main へ適用する
    /// （`feat/merkle-hlc-sync`、ADR-0062）。
    fn handle_merge_remote(
        &mut self,
        remote: Vec<StampedAction<D>>,
        base_revision: Revision,
    ) -> Result<MergeReport<D>, StoreError> {
        self.ensure_primary()?;
        if base_revision > self.revision {
            return Err(StoreError::ReplicationGap {
                expected: self.revision,
                received: base_revision,
            });
        }

        // 共通祖先以降のプライマリ側操作をバックログから取り出す
        let deltas: Vec<Arc<ReplicationDelta<D>>> = self
            .backlog
            .lock()
            .map(|b| {
                b.iter()
                    .filter(|d| d.revision > base_revision)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        // 追い出し分を除いた最古のエントリが base_revision から始まっていなければ、
        // 共通祖先はバックログの外（スナップショット再同期が必要）
        if let Some(first) = deltas.first() {
            if first.prev_revision != base_revision {
                warn!(
                    base = base_revision.0,
                    oldest = first.prev_revision.0,
                    "merge remote: base revision outside the backlog"
                );
                return Err(StoreError::ReplicationGap {
                    expected: self.revision,
                    received: base_revision,
                });
            }
        }

        // ローカル適用済み操作の要約（リソース・HLC・由来ラベル）
        let mut local: Vec<LocalStamp> = Vec::new();
        for delta in &deltas {
            match &delta.change {
                MainChange::Action { origin, action } => {
                    local.push(LocalStamp {
                        resource: D::action_meta(action).resource,
                        hlc: delta.hlc,
                        origin_label: origin.clone(),
                    });
                }
                MainChange::BranchMerged {
                    approver, actions, ..
                } => {
                    for action in actions {
                        local.push(LocalStamp {
                            resource: D::action_meta(action).resource,
                            hlc: delta.hlc,
                            origin_label: format!("branch:{approver}"),
                        });
                    }
                }
                // Effect の結果・コミットの封印/復元はリソースを持たず、ローカルの
                // リソース競合判定には不要（ADR-0081）
                MainChange::EffectApplied { .. }
                | MainChange::Commit { .. }
                | MainChange::Restore { .. }
                | MainChange::Decision { .. } => {}
            }
        }

        let admission = resolve_concurrent(&local, remote);
        let escalated = admission.escalated;
        let superseded = admission.superseded;
        let mut applied = Vec::new();
        for stamped in admission.admitted {
            // 受け取ったイベントの HLC を先に取り込んで因果順序を保つ
            self.hlc.merge(stamped.hlc, self.env.now_ms());
            let outcome = self.handle_dispatch(stamped.origin, stamped.action);
            applied.push(outcome);
        }
        for stamped in &escalated {
            self.hlc.merge(stamped.hlc, self.env.now_ms());
        }

        Ok(MergeReport {
            applied,
            superseded,
            escalated,
        })
    }

    fn handle_approval_challenge(
        &mut self,
        approver_user_id: &str,
        branch_id: BranchId,
    ) -> Result<Option<ApprovalChallenge>, StoreError> {
        self.ensure_primary()?;
        let branch = self
            .shadow_branches
            .get(&branch_id)
            .cloned()
            .ok_or(StoreError::BranchNotFound(branch_id))?;
        if branch.pending_effect.is_none() {
            return Ok(None);
        }
        let nonce = *self
            .approval_nonces
            .entry(branch_id)
            .or_insert_with(|| random_uuid(self.env.entropy.as_ref()));
        build_challenge(approver_user_id, &branch, nonce).map(Some)
    }

    /// `Irreversible` な Effect を含むブランチの承認署名を検証する（ADR-0041）。
    fn verify_attestation(
        &self,
        approver_user_id: &str,
        branch: &ShadowBranch<D>,
        attestation: Option<&ApprovalAttestation>,
    ) -> Result<(), StoreError> {
        let attestation = attestation.ok_or(StoreError::AttestationRequired(branch.branch_id))?;
        let nonce = self
            .approval_nonces
            .get(&branch.branch_id)
            .copied()
            .ok_or_else(|| {
                StoreError::AttestationRejected(
                    "no approval challenge has been issued for this branch".into(),
                )
            })?;
        let challenge = build_challenge(approver_user_id, branch, nonce)?;
        let device = self
            .approval_devices
            .verify(&challenge, attestation)
            .map_err(|e| StoreError::AttestationRejected(e.to_string()))?;
        if device.kind.is_hardware_backed() {
            info!(
                device = %device.device_id,
                kind = ?device.kind,
                approver = %approver_user_id,
                "approval attestation verified"
            );
        } else {
            warn!(
                device = %device.device_id,
                approver = %approver_user_id,
                "approval attested by a software key without user verification (development only)"
            );
        }
        Ok(())
    }

    fn verify_approval_proof(
        &self,
        branch: &ShadowBranch<D>,
        proof: &ApprovalProof,
    ) -> Result<VerifiedApproval, StoreError> {
        let risk_score = branch_effective_risk_score(branch, &self.risk_policy);
        let requirement = self
            .acceptance_policy
            .requirement(risk_score, branch.pending_effect.is_some());
        match proof {
            ApprovalProof::Human {
                user_id,
                attestation,
            } => {
                if user_id.trim().is_empty() {
                    return Err(StoreError::ApprovalProofRejected(
                        "human approver user_id must not be empty".to_string(),
                    ));
                }
                // 人間であっても、ブランチに書き込んだエージェントとしては承認できない
                if branch.was_written_by(user_id) {
                    return Err(StoreError::ApprovalProofRejected(
                        "self-approval is not permitted".to_string(),
                    ));
                }
                let mut records = Vec::new();
                if requirement == ApprovalRequirement::AgentThenHuman {
                    let co = self
                        .co_approvals
                        .get(&branch.branch_id)
                        .ok_or(StoreError::AgentApprovalRequired(branch.branch_id))?;
                    let current = branch
                        .evaluation_digest()
                        .map_err(StoreError::ApprovalProofRejected)?;
                    if co.inputs_digest != current {
                        return Err(StoreError::ApprovalProofRejected(
                            "the supervisor's approval is stale: the branch changed after it was given"
                                .to_string(),
                        ));
                    }
                    if co.record.approver_id == *user_id {
                        return Err(StoreError::ApprovalProofRejected(
                            "one principal cannot give both approvals".to_string(),
                        ));
                    }
                    records.push(co.record.clone());
                }
                if branch.pending_effect.is_some() || attestation.is_some() {
                    self.verify_attestation(user_id, branch, attestation.as_ref())?;
                }
                records.push(ApprovalRecord::from_human(
                    user_id.clone(),
                    attestation.as_ref(),
                    branch.escalation.is_some(),
                ));
                Ok(VerifiedApproval {
                    records,
                    charge: None,
                    awaiting_human: false,
                })
            }
            ApprovalProof::Agent {
                agent_id,
                token,
                policy_evaluation,
            } => {
                if agent_id.trim().is_empty() {
                    return Err(StoreError::ApprovalProofRejected(
                        "agent approver id must not be empty".to_string(),
                    ));
                }
                // 不変条件 4: Irreversible 操作を含むブランチはエージェントだけでは承認できない。
                // 受け付け方針が人間だけを求めるブランチも同様に断る。
                if requirement == ApprovalRequirement::HumanOnly {
                    return Err(StoreError::HumanApprovalRequired);
                }
                // 自己承認の拒否: ブランチに書き込んだエージェントと、同じトークン（派生を含む）を禁止する
                if branch.was_written_by(agent_id)
                    || branch.was_written_by(&token.subject)
                    || Some(token.id) == branch.provenance.token_id
                {
                    return Err(StoreError::ApprovalProofRejected(
                        "self-approval is not permitted".to_string(),
                    ));
                }

                let now_ms = self.env.now_ms();
                let used_budget = *self.token_budget_used.get(&token.id).unwrap_or(&0);
                let resources: Vec<String> = if branch.action_log.is_empty() {
                    vec![format!("/{}", D::domain_name())]
                } else {
                    branch
                        .action_log
                        .iter()
                        .map(|act| D::action_meta(act).resource)
                        .collect()
                };
                let req = CapabilityCheckRequest {
                    caller_subject: agent_id,
                    action: ACTION_APPROVE_BRANCH,
                    resource: &resources[0],
                    side_effect: SideEffectLevel::Reversible,
                    cost: 1,
                    used_budget,
                    now_ms,
                };
                let grant = self.authority.verify(token, &req)?;
                for resource in &resources[1..] {
                    if !resource.starts_with(&grant.resource_prefix) {
                        return Err(StoreError::CapabilityDenied(
                            CapabilityError::ResourceOutOfScope {
                                resource: resource.clone(),
                                prefix: grant.resource_prefix,
                            },
                        ));
                    }
                }
                if let Some(domains) = &grant.allowed_domains {
                    if !domains.contains(D::domain_name()) {
                        return Err(StoreError::CapabilityDenied(
                            CapabilityError::DomainNotPermitted {
                                domain: D::domain_name().to_string(),
                            },
                        ));
                    }
                }
                if risk_score > grant.max_risk_score {
                    return Err(StoreError::CapabilityDenied(
                        CapabilityError::RiskScoreExceeded {
                            score: risk_score,
                            max: grant.max_risk_score,
                        },
                    ));
                }
                self.check_approval_limits(token.id, now_ms)?;

                policy_evaluation
                    .validate()
                    .map_err(StoreError::ApprovalProofRejected)?;
                if policy_evaluation.verdict != PolicyVerdict::Approve {
                    return Err(StoreError::ApprovalProofRejected(format!(
                        "policy evaluation verdict is {:?}; ApproveBranch requires Approve",
                        policy_evaluation.verdict
                    )));
                }
                let expected_digest = branch
                    .evaluation_digest()
                    .map_err(StoreError::ApprovalProofRejected)?;
                if policy_evaluation.inputs_digest != expected_digest {
                    return Err(StoreError::ApprovalProofRejected(
                        "policy evaluation inputs_digest does not match current branch state"
                            .to_string(),
                    ));
                }

                let awaiting_human = requirement == ApprovalRequirement::AgentThenHuman;
                if awaiting_human
                    && self
                        .co_approvals
                        .get(&branch.branch_id)
                        .is_some_and(|co| co.inputs_digest == expected_digest)
                {
                    return Err(StoreError::ApprovalProofRejected(
                        "a supervisor approval is already recorded for this branch".to_string(),
                    ));
                }
                Ok(VerifiedApproval {
                    records: vec![ApprovalRecord::from_agent(
                        agent_id.clone(),
                        token,
                        policy_evaluation.clone(),
                        branch.escalation.is_some(),
                    )],
                    charge: Some(AgentCharge {
                        token_id: token.id,
                        next_budget: used_budget.saturating_add(1),
                        inputs_digest: expected_digest,
                    }),
                    awaiting_human,
                })
            }
        }
    }

    /// 承認者トークンの承認回数・頻度が方針の上限に達していないか確かめる（ADR-0088）。
    fn check_approval_limits(&self, token_id: Uuid, now_ms: u64) -> Result<(), StoreError> {
        let empty = ApprovalUsage::default();
        let usage = self.approval_usage.get(&token_id).unwrap_or(&empty);
        let recent: Vec<u64> = usage.recent_ms.iter().copied().collect();
        self.acceptance_policy
            .limits
            .check(usage.total, &recent, now_ms)
            .map_err(|breach| StoreError::ApprovalLimitExceeded {
                token_id,
                reason: match breach {
                    LimitBreach::Total { max } => format!("at most {max} approvals per token"),
                    LimitBreach::Window { max, window_ms } => {
                        format!("at most {max} approvals per {window_ms} ms")
                    }
                },
            })
    }

    /// 受け付けた承認の消費（トークン予算と承認回数・時刻）を記録する。
    fn charge_approval(&mut self, charge: &AgentCharge) {
        let now_ms = self.env.now_ms();
        self.token_budget_used
            .insert(charge.token_id, charge.next_budget);
        let window_ms = self.acceptance_policy.limits.window_ms;
        let usage = self.approval_usage.entry(charge.token_id).or_default();
        usage.total = usage.total.saturating_add(1);
        usage.recent_ms.push_back(now_ms);
        // 窓より古い時刻は数える必要がないので捨てる
        let since = now_ms.saturating_sub(window_ms);
        while usage.recent_ms.front().is_some_and(|&t| t <= since) {
            usage.recent_ms.pop_front();
        }
    }

    fn handle_approve(
        &mut self,
        branch_id: BranchId,
        expected_base_revision: Option<Revision>,
        proof: &ApprovalProof,
    ) -> Result<DispatchOutcome<D>, StoreError> {
        self.ensure_primary()?;
        let branch = self
            .shadow_branches
            .get(&branch_id)
            .cloned()
            .ok_or(StoreError::BranchNotFound(branch_id))?;

        if let Some(expected) = expected_base_revision {
            if branch.base_revision != expected {
                return Err(StoreError::ConflictError(format!(
                    "branch base revision {:?} differs from expected {:?}",
                    branch.base_revision, expected
                )));
            }
        }

        let verified = self.verify_approval_proof(&branch, proof)?;

        // 受け付け方針が人間の承認も要するときは、エージェントの承認を記録して待つ
        if verified.awaiting_human {
            let charge = verified
                .charge
                .expect("an awaiting approval always comes from an agent proof");
            let record = verified
                .records
                .into_iter()
                .next()
                .expect("an agent proof yields one approval record");
            self.charge_approval(&charge);
            self.co_approvals.insert(
                branch_id,
                CoApproval {
                    inputs_digest: charge.inputs_digest,
                    record,
                },
            );
            info!(branch = ?branch_id, "supervisor approval recorded; awaiting a human approval");
            return Ok(DispatchOutcome::ApprovalRecorded {
                branch_id,
                awaiting: ApproverKind::Human,
            });
        }

        // 承認直前の最終 guard 検証（TOCTOU 対策）
        if let Some(pending) = &branch.pending_effect {
            // リプレイベースで直前状態を再構築して guard を確認
            let mut pre_state = self.main_state.clone();
            for act in &branch.action_log {
                let pre_computed = D::compute(&pre_state);
                D::check_guard(&pre_state, &pre_computed, act).map_err(|reason| {
                    StoreError::ConflictError(format!("action guard failed at commit: {reason}"))
                })?;
                pre_state = D::transition(&pre_state, act).new_state;
            }
            let pre_computed = D::compute(&pre_state);
            D::check_guard(&pre_state, &pre_computed, &pending.trigger_action).map_err(
                |reason| {
                    StoreError::ConflictError(format!(
                        "pending effect guard failed at commit: {reason}"
                    ))
                },
            )?;
        }

        // 判定台帳に残すブランチのダイジェスト（ADR-0089）。状態を変える前に求める
        let branch_digest = if D::SUPPORTS_HISTORY {
            Some(
                branch
                    .evaluation_digest()
                    .map_err(StoreError::HistoryError)?,
            )
        } else {
            None
        };

        if let Some(charge) = &verified.charge {
            self.charge_approval(charge);
        }
        let approver_label = proof.commit_approver_label();

        // 原子的コミット：Main ポインタを O(1) で差し替え
        let prev_revision = self.revision;
        let mut merged_actions = branch.action_log.clone();
        if let Some(pending) = &branch.pending_effect {
            merged_actions.push(pending.trigger_action.clone());
        }
        self.main_state = branch.draft_state;
        self.main_computed = branch.draft_computed;
        self.revision = self.revision.next();
        self.hlc.tick(self.env.now_ms());
        self.emit_replication(
            prev_revision,
            MainChange::BranchMerged {
                branch_id,
                approver: approver_label.clone(),
                actions: merged_actions,
            },
        );

        // 承認でコミットを封印する（`feat/vfs-history`、ADR-0081）。来歴ダイジェストには
        // 起点エージェント・Capability・承認証明レコード・承認署名のダイジェストを記録する。
        if let Some(branch_digest) = branch_digest {
            let approvals = verified.records.clone();
            let mut provenance = branch.provenance.clone();
            for record in verified.records {
                provenance.record_approval(record, approver_label.clone());
            }
            self.hlc.tick(self.env.now_ms());
            let meta = CommitMeta {
                hlc: self.hlc,
                origin: CommitOrigin::Agent {
                    agent_id: branch.agent_id.clone(),
                },
                approver: Some(approver_label.clone()),
                provenance,
                message: None,
            };
            let prev_commit_revision = self.revision;
            let head_before = D::history_head(&self.main_state);
            self.main_state = D::seal_commit(&self.main_state, &meta);
            self.main_computed = D::compute(&self.main_state);
            self.revision = self.revision.next();
            self.emit_replication(prev_commit_revision, MainChange::Commit { meta });

            // ツリーが変わらずコミットが封印されなくても、承認は台帳に必ず残す（ADR-0089）
            let head_after = D::history_head(&self.main_state);
            let commit = if head_after == head_before {
                None
            } else {
                head_after
            };
            self.record_decision(
                branch_id,
                branch.agent_id.clone(),
                branch_digest,
                BranchDecision::Approved {
                    approvals,
                    effect_id: branch.pending_effect.as_ref().map(|p| p.effect_id),
                    commit,
                },
            );
        }

        self.shadow_branches.remove(&branch_id);
        self.approval_nonces.remove(&branch_id);
        self.co_approvals.remove(&branch_id);

        let dispatched_effect = branch
            .pending_effect
            .map(|pending| self.spawn_effect_worker_with_id(pending.effect_id, pending.effect));

        // 他の残存 ShadowBranch があれば新 Main 上へ自動リベース
        self.auto_rebase_all();

        self.publish_snapshot();
        info!(
            approver = %approver_label,
            branch = ?branch_id,
            revision = self.revision.0,
            "ShadowBranch approved and committed to Main"
        );
        let _ = self.events_tx.send(StoreEvent::BranchApproved {
            branch_id,
            new_revision: self.revision,
            dispatched_effect,
        });

        Ok(DispatchOutcome::Approved {
            branch_id,
            revision: self.revision,
            dispatched_effect,
        })
    }

    fn handle_reject(
        &mut self,
        user_id: &str,
        branch_id: BranchId,
    ) -> Result<DispatchOutcome<D>, StoreError> {
        self.ensure_primary()?;
        let branch = self
            .shadow_branches
            .get(&branch_id)
            .cloned()
            .ok_or(StoreError::BranchNotFound(branch_id))?;
        // 判定台帳に残すダイジェストは、ブランチを捨てる前に求める（ADR-0089）
        let branch_digest = if D::SUPPORTS_HISTORY {
            Some(
                branch
                    .evaluation_digest()
                    .map_err(StoreError::HistoryError)?,
            )
        } else {
            None
        };
        self.shadow_branches.remove(&branch_id);
        self.approval_nonces.remove(&branch_id);
        self.co_approvals.remove(&branch_id);
        if let Some(branch_digest) = branch_digest {
            self.record_decision(
                branch_id,
                branch.agent_id.clone(),
                branch_digest,
                BranchDecision::Rejected {
                    rejected_by: user_id.to_string(),
                },
            );
        }
        self.publish_snapshot();
        info!(user = %user_id, branch = ?branch_id, "ShadowBranch rejected and rolled back");
        let _ = self
            .events_tx
            .send(StoreEvent::BranchRejected { branch_id });
        Ok(DispatchOutcome::Rejected { branch_id })
    }

    /// ブランチの承認・却下を判定台帳へ追記し、複製ログに流す（ADR-0089）。
    fn record_decision(
        &mut self,
        branch_id: BranchId,
        agent_id: String,
        branch_digest: [u8; 32],
        decision: BranchDecision,
    ) {
        self.hlc.tick(self.env.now_ms());
        let entry = DecisionEntry {
            hlc: self.hlc,
            branch_id,
            agent_id,
            branch_digest,
            decision,
        };
        let prev_revision = self.revision;
        self.main_state = D::record_decision(&self.main_state, &entry);
        self.main_computed = D::compute(&self.main_state);
        self.revision = self.revision.next();
        self.emit_replication(prev_revision, MainChange::Decision { entry });
    }

    /// 履歴を持たないドメインへの履歴操作を拒否する（ADR-0081）。
    fn ensure_history_supported() -> Result<(), StoreError> {
        if D::SUPPORTS_HISTORY {
            Ok(())
        } else {
            Err(StoreError::HistoryError(format!(
                "domain '{}' does not keep a commit history",
                D::domain_name()
            )))
        }
    }

    /// 現在の作業状態をコミットとして封印する（人間の明示的コミット、ADR-0081）。
    fn handle_commit_history(
        &mut self,
        origin: &Origin,
        message: Option<String>,
    ) -> Result<DispatchOutcome<D>, StoreError> {
        self.ensure_primary()?;
        Self::ensure_history_supported()?;
        self.hlc.tick(self.env.now_ms());
        let meta = self.commit_meta(origin, Provenance::default(), None, message);
        let prev_revision = self.revision;
        self.main_state = D::seal_commit(&self.main_state, &meta);
        self.main_computed = D::compute(&self.main_state);
        self.revision = self.revision.next();
        self.emit_replication(prev_revision, MainChange::Commit { meta });
        self.publish_snapshot();
        let origin_label = match origin {
            Origin::Human { user_id } => format!("Human:{user_id}"),
            Origin::System => "System".to_string(),
            Origin::Agent { agent_id, .. } => format!("Agent:{agent_id}"),
        };
        let _ = self.events_tx.send(StoreEvent::StateCommitted {
            revision: self.revision,
            origin_label,
            action_name: "commit".to_string(),
        });
        Ok(DispatchOutcome::CommittedToMain {
            revision: self.revision,
            dispatched_effect: None,
        })
    }

    /// 過去のコミットを復元する新しいコミットを作る（巻き戻し。履歴は書き換えない、ADR-0081）。
    fn handle_restore_history(
        &mut self,
        origin: &Origin,
        target_id: String,
        message: Option<String>,
    ) -> Result<DispatchOutcome<D>, StoreError> {
        self.ensure_primary()?;
        Self::ensure_history_supported()?;
        self.hlc.tick(self.env.now_ms());
        let meta = self.commit_meta(origin, Provenance::default(), None, message);
        let prev_revision = self.revision;
        self.main_state = D::restore_commit(&self.main_state, &target_id, &meta)
            .map_err(StoreError::HistoryError)?;
        self.main_computed = D::compute(&self.main_state);
        self.revision = self.revision.next();
        self.emit_replication(prev_revision, MainChange::Restore { target_id, meta });
        self.auto_rebase_all();
        self.publish_snapshot();
        let origin_label = match origin {
            Origin::Human { user_id } => format!("Human:{user_id}"),
            Origin::System => "System".to_string(),
            Origin::Agent { agent_id, .. } => format!("Agent:{agent_id}"),
        };
        let _ = self.events_tx.send(StoreEvent::StateCommitted {
            revision: self.revision,
            origin_label,
            action_name: "restore".to_string(),
        });
        Ok(DispatchOutcome::CommittedToMain {
            revision: self.revision,
            dispatched_effect: None,
        })
    }

    /// `Origin` と来歴からコミットメタデータを組み立てる。
    fn commit_meta(
        &self,
        origin: &Origin,
        provenance: Provenance,
        approver: Option<String>,
        message: Option<String>,
    ) -> CommitMeta {
        let origin = match origin {
            Origin::Human { user_id } => CommitOrigin::Human {
                user_id: user_id.clone(),
            },
            Origin::System => CommitOrigin::System,
            Origin::Agent { agent_id, .. } => CommitOrigin::Agent {
                agent_id: agent_id.clone(),
            },
        };
        CommitMeta {
            hlc: self.hlc,
            origin,
            approver,
            provenance,
            message,
        }
    }

    fn handle_effect_completed(
        &mut self,
        effect_id: EffectId,
        result: Result<D::EffectResult, String>,
    ) {
        self.running_effects.remove(&effect_id);
        match result {
            Ok(effect_result) => {
                let prev_revision = self.revision;
                self.main_state = D::apply_effect_result(&self.main_state, effect_result.clone());
                self.main_computed = D::compute(&self.main_state);
                self.revision = self.revision.next();
                self.hlc.tick(self.env.now_ms());
                self.emit_replication(
                    prev_revision,
                    MainChange::EffectApplied {
                        effect_id,
                        result: effect_result,
                    },
                );
                // Effect の結果でツリーが変わった場合（例: Mount の Loaded）は、System の
                // コミットとして封印する（ADR-0081）。persisted のみ変わる Flushed は対象外。
                if D::SUPPORTS_HISTORY && D::has_uncommitted_changes(&self.main_state) {
                    self.hlc.tick(self.env.now_ms());
                    let meta = CommitMeta::system(self.hlc);
                    let prev_commit_revision = self.revision;
                    self.main_state = D::seal_commit(&self.main_state, &meta);
                    self.main_computed = D::compute(&self.main_state);
                    self.revision = self.revision.next();
                    self.emit_replication(prev_commit_revision, MainChange::Commit { meta });
                }
                self.auto_rebase_all();
                self.publish_snapshot();
                let _ = self.events_tx.send(StoreEvent::EffectCompleted {
                    effect_id,
                    new_revision: self.revision,
                });
            }
            Err(error) => {
                warn!(effect = ?effect_id, error = %error, "Async effect failed");
                let _ = self
                    .events_tx
                    .send(StoreEvent::EffectFailed { effect_id, error });
            }
        }
    }

    /// 人間操作や Effect 完了で Main が進んだとき、全 `ShadowBranch` を新しい Main リビジョン上へ自動リベースする。
    /// `#[guard]` 条件が崩れたブランチは破棄し、`BranchConflicted` イベントで AI へ再計画を促す。
    fn auto_rebase_all(&mut self) {
        let branch_ids: Vec<BranchId> = self.shadow_branches.keys().copied().collect();
        for bid in branch_ids {
            let Some(mut branch) = self.shadow_branches.get(&bid).cloned() else {
                continue;
            };

            let mut replayed_state = self.main_state.clone();
            let mut conflict_reason: Option<String> = None;

            // 1. Reversible 操作ログを順番にリプレイ
            for act in &branch.action_log {
                let cur_computed = D::compute(&replayed_state);
                if let Err(reason) = D::check_guard(&replayed_state, &cur_computed, act) {
                    conflict_reason = Some(format!(
                        "guard violated during replay of action '{}': {reason}",
                        D::action_meta(act).name
                    ));
                    break;
                }
                replayed_state = D::transition(&replayed_state, act).new_state;
            }

            // 2. 保留中の Irreversible Effect があれば、リベース後状態で guard と遷移を再評価
            if conflict_reason.is_none() {
                if let Some(pending) = &mut branch.pending_effect {
                    let pre_computed = D::compute(&replayed_state);
                    match D::check_guard(&replayed_state, &pre_computed, &pending.trigger_action) {
                        Ok(()) => {
                            let out = D::transition(&replayed_state, &pending.trigger_action);
                            replayed_state = out.new_state;
                            if let Some(refreshed_effect) = out.pending_effect {
                                pending.effect = refreshed_effect;
                            }
                        }
                        Err(reason) => {
                            conflict_reason = Some(format!(
                                "pending effect guard invalidated by concurrent Main update: {reason}"
                            ));
                        }
                    }
                }
            }

            if let Some(reason) = conflict_reason {
                warn!(
                    branch = ?bid,
                    agent = %branch.agent_id,
                    reason = %reason,
                    "ShadowBranch conflicted during auto-rebase; discarding branch"
                );
                self.shadow_branches.remove(&bid);
                self.approval_nonces.remove(&bid);
                self.co_approvals.remove(&bid);
                let _ = self.events_tx.send(StoreEvent::BranchConflicted {
                    branch_id: bid,
                    agent_id: branch.agent_id,
                    reason,
                });
            } else {
                let replayed_actions = branch.action_log.len();
                branch.base_revision = self.revision;
                branch.draft_computed = D::compute(&replayed_state);
                branch.diff = D::diff_states(&self.main_state, &replayed_state);
                branch.draft_state = replayed_state;
                self.shadow_branches.insert(bid, branch);
                debug!(
                    branch = ?bid,
                    new_base_revision = self.revision.0,
                    replayed_actions,
                    "ShadowBranch auto-rebased cleanly"
                );
                let _ = self.events_tx.send(StoreEvent::BranchRebased {
                    branch_id: bid,
                    new_base_revision: self.revision,
                    replayed_actions,
                });
            }
        }
    }

    fn spawn_effect_worker(&mut self, effect: D::Effect) -> EffectId {
        let effect_id = EffectId::random(self.env.entropy.as_ref());
        self.spawn_effect_worker_with_id(effect_id, effect)
    }

    fn spawn_effect_worker_with_id(&mut self, effect_id: EffectId, effect: D::Effect) -> EffectId {
        let cancel = CancellationToken::new();
        self.running_effects.insert(effect_id, cancel.clone());
        let tx = self.self_tx.clone();
        let ctx = self.effect_context.clone();

        tokio::spawn(async move {
            let fut = D::execute_effect(ctx, effect, cancel);
            let result = fut.await;
            let _ = tx
                .send(Envelope::InternalEffectCompleted { effect_id, result })
                .await;
        });

        effect_id
    }

    fn publish_snapshot(&self) {
        let snapshot = Arc::new(Snapshot {
            revision: self.revision,
            hlc: self.hlc,
            main_state: self.main_state.clone(),
            main_computed: self.main_computed.clone(),
            shadow_branches: self.shadow_branches.clone(),
        });
        self.published.store(snapshot);
    }
}

// ─── TenantRegistry ────────────────────────────────────────────────────────

/// ユーザーごとに独立した `OsCoreStore` を管理する薄いルーター層（ADR-0039）。
///
/// # 設計原則
/// - `get_or_create` / `get_or_create_with_policy` は冪等。同じ `user_id` で
///   二度呼ぶと同じ `StoreHandle<D>` を返す。
/// - テナント間で共有されるのは `CapabilityAuthority`（読取専用の検証のみ）だけ。
///   `Main` 状態・`ShadowBranch` 群・トークン予算・`RiskPolicy` は完全分離。
/// - `node_id` はアトミックカウンタで割り当てる。M4 分散同期で HLC 競合解決に使う。
///
/// # スレッド安全性
/// 内部マップは `tokio::sync::RwLock` で保護する。テナント作成・削除は低頻度なので
/// 書き込みロックの競合はほぼ発生しない。
#[derive(Debug)]
pub struct TenantRegistry<D: EffectExecutor> {
    authority: std::sync::Arc<CapabilityAuthority>,
    tenants: tokio::sync::RwLock<std::collections::HashMap<String, TenantEntry<D>>>,
    next_node_id: std::sync::atomic::AtomicU32,
    queue_capacity: usize,
}

/// レジストリが保持するテナントエントリ。
#[derive(Debug)]
struct TenantEntry<D: EffectExecutor> {
    handle: StoreHandle<D>,
    join: tokio::task::JoinHandle<()>,
}

impl<D: EffectExecutor> TenantEntry<D> {
    /// `Envelope::Shutdown` を送り、イベントループの終了まで待つ。
    async fn shutdown(self) {
        self.handle.shutdown().await;
        if let Err(err) = self.join.await {
            tracing::warn!(error = %err, "TenantRegistry: store task ended abnormally");
        }
    }
}

impl<D: EffectExecutor> TenantRegistry<D> {
    /// 新しいレジストリを作成する。`queue_capacity` は各テナントストアの
    /// MPSC キュー深さ（`OsCoreStore::spawn` の第3引数と同じ意味）。
    pub fn new(authority: std::sync::Arc<CapabilityAuthority>, queue_capacity: usize) -> Self {
        Self {
            authority,
            tenants: tokio::sync::RwLock::new(std::collections::HashMap::new()),
            next_node_id: std::sync::atomic::AtomicU32::new(1),
            queue_capacity,
        }
    }

    /// `user_id` のテナントハンドルを返す。存在しなければデフォルトの `RiskPolicy` で起動する。
    pub async fn get_or_create(&self, user_id: &str) -> StoreHandle<D> {
        self.get_or_create_with_policy(user_id, penumbra_core::risk::RiskPolicy::default())
            .await
    }

    /// `user_id` のテナントハンドルを返す。存在しなければ指定した `RiskPolicy` で起動する。
    /// すでに存在するテナントには `policy` は適用されない（冪等性を維持するため）。
    pub async fn get_or_create_with_policy(
        &self,
        user_id: &str,
        policy: penumbra_core::risk::RiskPolicy,
    ) -> StoreHandle<D> {
        // 高速パス：読み取りロックで既存テナントを探す
        {
            let guard = self.tenants.read().await;
            if let Some(entry) = guard.get(user_id) {
                return entry.handle.clone();
            }
        }

        // 低速パス：書き込みロックを取得してから再確認（TOCTOU 防止）
        let mut guard = self.tenants.write().await;
        if let Some(entry) = guard.get(user_id) {
            return entry.handle.clone();
        }

        let node_id = self
            .next_node_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (handle, join) = OsCoreStore::<D>::spawn_with_policy(
            self.authority.clone(),
            node_id,
            self.queue_capacity,
            policy,
        );
        tracing::info!(user_id = %user_id, node_id = node_id, "TenantRegistry: spawned new OsCoreStore");
        guard.insert(
            user_id.to_string(),
            TenantEntry {
                handle: handle.clone(),
                join,
            },
        );
        handle
    }

    /// テナントのストアをシャットダウンしてレジストリから削除する。
    /// ストアのイベントループが終了するまで待ってから戻る。
    /// 存在しない `user_id` を渡した場合は何もしない。
    pub async fn remove(&self, user_id: &str) {
        let entry = {
            let mut guard = self.tenants.write().await;
            guard.remove(user_id)
        };
        if let Some(entry) = entry {
            entry.shutdown().await;
            tracing::info!(user_id = %user_id, "TenantRegistry: tenant removed");
        }
    }

    /// 現在登録されているテナントの `user_id` 一覧を返す。
    pub async fn tenant_ids(&self) -> Vec<String> {
        let guard = self.tenants.read().await;
        guard.keys().cloned().collect()
    }

    /// 登録テナント数を返す。
    pub async fn len(&self) -> usize {
        self.tenants.read().await.len()
    }

    /// テナントが存在しない場合 `true` を返す。
    pub async fn is_empty(&self) -> bool {
        self.tenants.read().await.is_empty()
    }

    /// すべてのテナントをシャットダウンしてレジストリを空にする。
    pub async fn shutdown_all(&self) {
        let entries: Vec<TenantEntry<D>> = {
            let mut guard = self.tenants.write().await;
            guard.drain().map(|(_, e)| e).collect()
        };
        for entry in entries {
            entry.shutdown().await;
        }
        tracing::info!("TenantRegistry: all tenants shut down");
    }
}

/// 承認者が署名する内容を、現在のブランチ状態から組み立てる（ADR-0041）。
/// リベースで `base_revision` や差分が変われば内容も変わり、古い署名は無効になる。
fn build_challenge<D: StateDomain>(
    approver_user_id: &str,
    branch: &ShadowBranch<D>,
    nonce: Uuid,
) -> Result<ApprovalChallenge, StoreError> {
    let encode_err = |e: serde_json::Error| {
        StoreError::AttestationRejected(format!("cannot encode approval payload: {e}"))
    };
    let pending = branch.pending_effect.as_ref().ok_or_else(|| {
        StoreError::AttestationRejected("branch has no pending irreversible effect".into())
    })?;
    let effect = serde_json::to_vec(&pending.effect).map_err(encode_err)?;
    let diff = serde_json::to_vec(&branch.diff).map_err(encode_err)?;
    Ok(ApprovalChallenge {
        branch_id: branch.branch_id.0,
        effect_id: pending.effect_id.0,
        base_revision: branch.base_revision.0,
        approver_user_id: approver_user_id.to_string(),
        nonce,
        summary: pending.summary.clone(),
        payload_digest: ApprovalChallenge::payload_digest(&[&effect, &diff]),
    })
}

/// Main 状態のダイジェスト（シリアライズ表現の SHA-256、ADR-0044）。
/// 状態は順序付きコンテナで構成されるため、同じ状態は同じバイト列になる。
fn state_digest<D: StateDomain>(state: &D::State) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    // シリアライズに失敗する状態は複製できないが、ダイジェストは空入力として扱い
    // （食い違いはレプリカ側で検出される）、イベントループを止めない
    let bytes = serde_json::to_vec(state).unwrap_or_default();
    Sha256::digest(bytes).into()
}

/// ブランチ内の全アクションおよびエスカレーション結果から実効リスクスコアの最大値を求める。
fn branch_effective_risk_score<D: StateDomain>(
    branch: &ShadowBranch<D>,
    policy: &RiskPolicy,
) -> u8 {
    let mut max_score = branch.escalation.as_ref().map_or(0, |e| e.effective_score);
    if let Some(pending) = &branch.pending_effect {
        max_score = max_score.max(pending.risk_score);
    }
    let diff_entry_count = branch.diff.entries.len();
    for act in &branch.action_log {
        let meta = D::action_meta(act);
        let assessment = RiskEvaluator::evaluate(
            policy,
            &RiskEvalContext {
                action_name: &meta.name,
                resource: &meta.resource,
                side_effect: meta.side_effect,
                base_risk_score: meta.risk_score,
                external_destination: meta.external_destination.as_deref(),
                monetary_amount: meta.monetary_amount,
                used_budget_after: 0,
                max_effect_budget: 0,
                diff_entry_count,
            },
        );
        max_score = max_score.max(assessment.effective_score);
    }
    max_score
}

/// Main 状態の Merkle ルート（`D::merkle_leaves` の投影、ADR-0062）。
/// VFS のようにシリアライズから外れたフィールドを持つドメインでは、
/// そこも含めた被覆になる。
fn merkle_root_of<D: StateDomain>(state: &D::State) -> [u8; 32] {
    MerkleIndex::build(D::merkle_leaves(state)).root()
}
