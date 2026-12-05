use crate::approval::EVALUATION_DIGEST_DOMAIN;
use crate::core_types::{HlcTimestamp, Revision, StateDiff, StateDomain};
use crate::history::Provenance;
use crate::risk::{RiskAssessment, RiskFactor};
use penumbra_capability::env::{Entropy, random_uuid};
use penumbra_capability::{CapabilityError, CapabilityToken, SideEffectLevel};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fmt::Debug;
use thiserror::Error;
use uuid::Uuid;

/// `ShadowBranch` の一意識別子。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct BranchId(pub Uuid);

impl BranchId {
    /// 注入された乱数源から新しい ID を作る（ADR-0048）。
    pub fn random(entropy: &dyn Entropy) -> Self {
        Self(random_uuid(entropy))
    }
}

/// 非同期 Effect 実行タスクの一意識別子。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct EffectId(pub Uuid);

impl EffectId {
    /// 注入された乱数源から新しい ID を作る（ADR-0048）。
    pub fn random(entropy: &dyn Entropy) -> Self {
        Self(random_uuid(entropy))
    }
}

/// 操作の主体。
#[derive(Debug, Clone)]
pub enum Origin {
    /// 人間からの物理・保護UI入力（原則として即座に Main へ適用）。
    Human { user_id: String },
    /// AIエージェント（Wasmサンドボックス / MCP経由）。`CapabilityToken` が必須。
    Agent {
        agent_id: String,
        token: Box<CapabilityToken>,
        /// 既存の `ShadowBranch` に続けて操作する場合に指定する。
        branch_id: Option<BranchId>,
    },
    /// OSコア内部からのシステム遷移（Effect完了反映等）。
    System,
}

/// `ShadowBranch` のライフサイクル状態。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BranchStatus {
    /// Reversible 操作を隔離適用中。
    Active,
    /// Irreversible 操作に到達し凍結中。Secure Chrome による人間の承認待ち。
    AwaitingApproval,
    /// 承認され Main へ原子的にコミット済み。
    Committed,
    /// 人間により却下されロールバック済み。
    Rejected,
    /// 人間の先行操作との自動リベース中に guard 違反が発生し競合破棄。
    Conflicted { reason: String },
}

/// 承認ゲートで凍結されている不可逆 Effect。
#[derive(Debug, Serialize)]
#[serde(bound = "")]
pub struct PendingEffect<D: StateDomain> {
    pub effect_id: EffectId,
    pub trigger_action: D::Action,
    pub effect: D::Effect,
    pub risk_score: u8,
    pub summary: String,
}

impl<D: StateDomain> Clone for PendingEffect<D> {
    fn clone(&self) -> Self {
        Self {
            effect_id: self.effect_id,
            trigger_action: self.trigger_action.clone(),
            effect: self.effect.clone(),
            risk_score: self.risk_score,
            summary: self.summary.clone(),
        }
    }
}

/// Copy-on-Write で Main から O(1) フォークされる AI 専用の仮状態空間。
#[derive(Debug, Serialize)]
#[serde(bound = "")]
pub struct ShadowBranch<D: StateDomain> {
    pub branch_id: BranchId,
    /// ブランチを作ったエージェント。
    pub agent_id: String,
    /// このブランチに変更を書き込んだすべてのエージェント（作成者を含む、ADR-0105）。
    /// 同じトークンから派生した委譲先は別の名前を持てるので、自己承認の判定に使う。
    pub contributors: BTreeSet<String>,
    pub base_revision: Revision,
    pub draft_state: D::State,
    pub draft_computed: D::Computed,
    pub action_log: Vec<D::Action>,
    pub pending_effect: Option<PendingEffect<D>>,
    /// 動的リスク評価による直近の異常検知・エスカレーション結果。
    pub escalation: Option<RiskAssessment>,
    /// このブランチを生んだ Capability の来歴ダイジェスト（`feat/vfs-history`、ADR-0081）。
    /// 秘密（トークン署名・HMAC）は含まず、承認時にコミットへ記録する。
    pub provenance: Provenance,
    pub diff: StateDiff,
    pub status: BranchStatus,
}

impl<D: StateDomain> Clone for ShadowBranch<D> {
    fn clone(&self) -> Self {
        Self {
            branch_id: self.branch_id,
            agent_id: self.agent_id.clone(),
            contributors: self.contributors.clone(),
            base_revision: self.base_revision,
            draft_state: self.draft_state.clone(),
            draft_computed: self.draft_computed.clone(),
            action_log: self.action_log.clone(),
            pending_effect: self.pending_effect.clone(),
            escalation: self.escalation.clone(),
            provenance: self.provenance.clone(),
            diff: self.diff.clone(),
            status: self.status.clone(),
        }
    }
}

impl<D: StateDomain> ShadowBranch<D> {
    /// `principal` がこのブランチの作成者か、変更を書き込んだエージェントか。
    #[must_use]
    pub fn was_written_by(&self, principal: &str) -> bool {
        self.agent_id == principal || self.contributors.contains(principal)
    }

    /// Deterministic SHA-256 digest of the branch inputs that a supervisor policy evaluates.
    ///
    /// Binds policy evaluations to the domain, branch identity, base revision, action log,
    /// diff, escalation state, and pending effect so that approvals cannot be replayed across
    /// branches or applied after an auto-rebase or branch mutation.
    ///
    /// # Errors
    /// Returns an error string if serializing any branch input fails.
    pub fn evaluation_digest(&self) -> Result<[u8; 32], String> {
        fn push_field(hasher: &mut Sha256, bytes: &[u8]) {
            hasher.update((bytes.len() as u64).to_be_bytes());
            hasher.update(bytes);
        }
        let action_log = serde_json::to_vec(&self.action_log)
            .map_err(|e| format!("cannot serialize action_log for evaluation digest: {e}"))?;
        let diff = serde_json::to_vec(&self.diff)
            .map_err(|e| format!("cannot serialize diff for evaluation digest: {e}"))?;
        let escalation = serde_json::to_vec(&self.escalation)
            .map_err(|e| format!("cannot serialize escalation for evaluation digest: {e}"))?;
        let pending_effect = serde_json::to_vec(&self.pending_effect)
            .map_err(|e| format!("cannot serialize pending_effect for evaluation digest: {e}"))?;

        let mut hasher = Sha256::new();
        push_field(&mut hasher, EVALUATION_DIGEST_DOMAIN);
        push_field(&mut hasher, D::domain_name().as_bytes());
        push_field(&mut hasher, self.branch_id.0.as_bytes());
        push_field(&mut hasher, &self.base_revision.0.to_be_bytes());
        push_field(&mut hasher, &action_log);
        push_field(&mut hasher, &diff);
        push_field(&mut hasher, &escalation);
        push_field(&mut hasher, &pending_effect);
        Ok(hasher.finalize().into())
    }
}

/// `ArcSwap` で全スレッド（コンポジタ・MCPルーター・Wasm読取）へロックフリー公開される不変スナップショット。
#[derive(Debug, Serialize)]
#[serde(bound = "")]
pub struct Snapshot<D: StateDomain> {
    pub revision: Revision,
    pub hlc: HlcTimestamp,
    pub main_state: D::State,
    pub main_computed: D::Computed,
    pub shadow_branches: imbl::OrdMap<BranchId, Box<ShadowBranch<D>>>,
}

impl<D: StateDomain> Clone for Snapshot<D> {
    fn clone(&self) -> Self {
        Self {
            revision: self.revision,
            hlc: self.hlc,
            main_state: self.main_state.clone(),
            main_computed: self.main_computed.clone(),
            shadow_branches: self.shadow_branches.clone(),
        }
    }
}

impl<D: StateDomain> Snapshot<D> {
    /// 承認待ち状態の `ShadowBranch` が1つ以上存在するか。
    pub fn has_pending_approval(&self) -> bool {
        self.shadow_branches
            .values()
            .any(|b| b.status == BranchStatus::AwaitingApproval)
    }

    /// 最新のアクティブまたは承認待ち `ShadowBranch` を返す。
    pub fn primary_shadow(&self) -> Option<&ShadowBranch<D>> {
        self.shadow_branches
            .values()
            .find(|b| b.status == BranchStatus::AwaitingApproval)
            .or_else(|| {
                self.shadow_branches
                    .values()
                    .find(|b| b.status == BranchStatus::Active)
            })
            .map(Box::as_ref)
    }
}

/// `OsCoreStore` がブロードキャストする監査・UI通知イベント。
#[derive(Debug, Clone)]
pub enum StoreEvent {
    StateCommitted {
        revision: Revision,
        origin_label: String,
        action_name: String,
    },
    ShadowUpdated {
        branch_id: BranchId,
        agent_id: String,
        base_revision: Revision,
        diff: StateDiff,
    },
    ApprovalRequired {
        branch_id: BranchId,
        agent_id: String,
        effect_id: Option<EffectId>,
        risk_score: u8,
        risk_factors: Vec<RiskFactor>,
        summary: String,
        diff: StateDiff,
    },
    RiskDenied {
        agent_id: String,
        action_name: String,
        risk_score: u8,
        reason: String,
    },
    BranchRebased {
        branch_id: BranchId,
        new_base_revision: Revision,
        replayed_actions: usize,
    },
    BranchConflicted {
        branch_id: BranchId,
        agent_id: String,
        reason: String,
    },
    BranchApproved {
        branch_id: BranchId,
        new_revision: Revision,
        dispatched_effect: Option<EffectId>,
    },
    BranchRejected {
        branch_id: BranchId,
    },
    EffectCompleted {
        effect_id: EffectId,
        new_revision: Revision,
    },
    EffectFailed {
        effect_id: EffectId,
        error: String,
    },
}

/// アクションディスパッチの結果。
#[derive(Debug, Serialize)]
#[serde(bound = "")]
pub enum DispatchOutcome<D: StateDomain> {
    /// `ReadOnly` 操作の結果（状態変更なし）。
    ReadOnly {
        revision: Revision,
        value: serde_json::Value,
    },
    /// Main 状態へ直接コミットされた（人間入力等）。
    CommittedToMain {
        revision: Revision,
        dispatched_effect: Option<EffectId>,
    },
    /// AI の Reversible 操作が `ShadowBranch` へ隔離適用された。
    IsolatedInShadow {
        branch_id: BranchId,
        base_revision: Revision,
        diff: StateDiff,
    },
    /// 不可逆操作または高リスク操作を検知し、`ShadowBranch` を凍結して承認ゲートを起動した。
    AwaitingApproval {
        branch_id: BranchId,
        effect_id: Option<EffectId>,
        risk_score: u8,
        risk_factors: Vec<RiskFactor>,
        summary: String,
        diff: StateDiff,
        side_effect: SideEffectLevel,
    },
    /// 承認により `ShadowBranch` が Main へ原子的にコミットされた。
    Approved {
        branch_id: BranchId,
        revision: Revision,
        dispatched_effect: Option<EffectId>,
    },
    /// 承認を 1 件受け付けたが、受け付け方針がまだ次の承認を要する（エージェント → 人間）。
    ApprovalRecorded {
        branch_id: BranchId,
        /// 次に必要な承認者の種類。
        awaiting: crate::approval::ApproverKind,
    },
    /// 却下により `ShadowBranch` がゼロコストで破棄された。
    Rejected { branch_id: BranchId },
    /// 実行中 Effect のキャンセル結果。
    EffectCancelled {
        effect_id: EffectId,
        was_running: bool,
    },
    /// 将来のドメイン固有拡張用マーカー。
    #[doc(hidden)]
    #[serde(skip)]
    DomainMarker(std::marker::PhantomData<D>),
}

impl<D: StateDomain> Clone for DispatchOutcome<D> {
    fn clone(&self) -> Self {
        match self {
            Self::ReadOnly { revision, value } => Self::ReadOnly {
                revision: *revision,
                value: value.clone(),
            },
            Self::CommittedToMain {
                revision,
                dispatched_effect,
            } => Self::CommittedToMain {
                revision: *revision,
                dispatched_effect: *dispatched_effect,
            },
            Self::IsolatedInShadow {
                branch_id,
                base_revision,
                diff,
            } => Self::IsolatedInShadow {
                branch_id: *branch_id,
                base_revision: *base_revision,
                diff: diff.clone(),
            },
            Self::AwaitingApproval {
                branch_id,
                effect_id,
                risk_score,
                risk_factors,
                summary,
                diff,
                side_effect,
            } => Self::AwaitingApproval {
                branch_id: *branch_id,
                effect_id: *effect_id,
                risk_score: *risk_score,
                risk_factors: risk_factors.clone(),
                summary: summary.clone(),
                diff: diff.clone(),
                side_effect: *side_effect,
            },
            Self::Approved {
                branch_id,
                revision,
                dispatched_effect,
            } => Self::Approved {
                branch_id: *branch_id,
                revision: *revision,
                dispatched_effect: *dispatched_effect,
            },
            Self::ApprovalRecorded {
                branch_id,
                awaiting,
            } => Self::ApprovalRecorded {
                branch_id: *branch_id,
                awaiting: *awaiting,
            },
            Self::Rejected { branch_id } => Self::Rejected {
                branch_id: *branch_id,
            },
            Self::EffectCancelled {
                effect_id,
                was_running,
            } => Self::EffectCancelled {
                effect_id: *effect_id,
                was_running: *was_running,
            },
            Self::DomainMarker(_) => Self::DomainMarker(std::marker::PhantomData),
        }
    }
}

/// `OsCoreStore` が返すエラー型。
#[derive(Debug, Error, Clone)]
pub enum StoreError {
    #[error("capability verification failed: {0}")]
    CapabilityDenied(#[from] CapabilityError),
    #[error("guard condition failed: {0}")]
    GuardFailed(String),
    #[error("branch {0:?} not found")]
    BranchNotFound(BranchId),
    #[error("branch {0:?} is frozen awaiting approval and cannot accept new actions")]
    BranchFrozen(BranchId),
    #[error(
        "branch {0:?} accepts actions only under the token that created it, or one attenuated from it"
    )]
    NotBranchOwner(BranchId),
    #[error("conflict during auto-rebase: {0}")]
    ConflictError(String),
    #[error("approval requires Human origin")]
    HumanApprovalRequired,
    #[error(
        "committing the irreversible effect of branch {0:?} requires a signature from the approver's registered device"
    )]
    AttestationRequired(BranchId),
    #[error("approval attestation rejected: {0}")]
    AttestationRejected(String),
    #[error("approval proof rejected: {0}")]
    ApprovalProofRejected(String),
    #[error("branch {0:?} needs a supervisor agent's approval before a human's")]
    AgentApprovalRequired(BranchId),
    #[error("approval limit reached for approver token {token_id}: {reason}")]
    ApprovalLimitExceeded {
        token_id: uuid::Uuid,
        reason: String,
    },
    #[error("this store is a read-only replica; changes must be made on the primary")]
    ReadOnlyReplica,
    #[error("replication is only accepted by a replica store")]
    NotAReplica,
    #[error("replication gap: replica is at {expected:?} but the delta starts at {received:?}")]
    ReplicationGap {
        expected: Revision,
        received: Revision,
    },
    #[error("replica diverged from the primary at {revision:?} (state digest mismatch)")]
    ReplicationDiverged { revision: Revision },
    #[error("action denied by dynamic risk policy (score={score}): {reason}")]
    RiskPolicyDenied { score: u8, reason: String },
    #[error("history operation failed: {0}")]
    HistoryError(String),
    #[error("store event loop has shut down")]
    StoreClosed,
}
