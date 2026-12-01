//! 複数 `OsCoreStore` ドメイン間の補償トランザクション（Saga パターン）の純粋モデルと回復計画（ADR-0076）。
//!
//! 非同期ランタイム（tokio）や I/O に一切依存せず、失敗発生箇所に応じた
//! `ShadowBranch` 破棄対象と逆順補償ステップ列を決定論的に算出する（Miri 検証対象）。

use crate::core_types::Revision;
use crate::runtime_model::{BranchId, EffectId};
use penumbra_capability::env::Entropy;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use thiserror::Error;
use uuid::Uuid;

/// 複数ドメインにまたがる Saga トランザクションの一意識別子。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SagaId(pub Uuid);

impl SagaId {
    /// 注入された乱数源から新しい `SagaId` を生成する（ADR-0048）。
    #[must_use]
    pub fn generate(entropy: &dyn Entropy) -> Self {
        Self(penumbra_capability::env::random_uuid(entropy))
    }
}

/// Saga を構成する単一ドメイン上のステップ定義（順方向操作＋補償操作の対）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SagaStepSpec {
    /// 対象ドメイン名（`StateDomain::domain_name()` と一致させる）。
    pub domain: String,
    /// 順方向に実行する MCP ツール名。
    pub forward_tool: String,
    /// 順方向ツールの JSON 引数。
    #[serde(default)]
    pub forward_args: Value,
    /// 後続ステップ失敗時に対象ドメインの状態・副作用を打ち消す補償 MCP ツール名。
    pub compensation_tool: String,
    /// 補償ツールの JSON 引数。
    #[serde(default)]
    pub compensation_args: Value,
    /// `true` の場合、Phase 1 ステージング時点の `base_revision` から Main が進んでいたら
    /// Phase 2 コミット時に `RevisionMismatch` で拒否し、逆順補償を起動する。
    #[serde(default)]
    pub pin_base_revision: bool,
}

/// 個々の Saga ステップの進行状態。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SagaStepState {
    Pending,
    Staged {
        branch_id: BranchId,
        base_revision: Revision,
        awaiting_approval: bool,
    },
    Committed {
        revision: Revision,
        effect_id: Option<EffectId>,
    },
    RolledBackShadow,
    Compensated {
        revision: Revision,
    },
    Failed {
        reason: String,
    },
    CompensationFailed {
        reason: String,
    },
}

/// Saga 全体のライフサイクル状態。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SagaStatus {
    /// 全ステップが `Reversible` として各ドメインの `ShadowBranch` に隔離準備済み（コミット可能）。
    StagedReady,
    /// 少なくとも 1 ステップが `Irreversible`（またはリスクエスカレーション）のため人間承認待ち。
    AwaitingApproval,
    /// 全ステップの Main コミット（および非同期 `Effect`）が正常完了。
    Completed,
    /// 人間の却下または Phase 1 ステージング失敗により、全 `ShadowBranch` を副作用ゼロで破棄完了。
    AbortedCleanly { reason: String },
    /// Phase 2 コミットまたは `Effect` 失敗後、先行コミット済みステップの逆順補償がすべて完了。
    AbortedAndCompensated { failed_step: usize, reason: String },
    /// 逆順補償の実行自体が失敗し、人間の手動介入が必要な状態。
    CompensationFailed {
        failed_step: usize,
        compensation_step: usize,
        reason: String,
    },
}

/// Saga の現在のスナップショット記録。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SagaRecord {
    pub saga_id: SagaId,
    pub agent_id: String,
    pub status: SagaStatus,
    pub specs: Vec<SagaStepSpec>,
    pub step_states: Vec<SagaStepState>,
    /// 逆順補償が実行・完了したドメイン名の順序付き監査ログ。
    #[serde(default)]
    pub compensated_domains: Vec<String>,
}

/// Phase 1 / Phase 2 失敗時に純粋プランナが算出する回復手順。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryPlan {
    /// 未コミットのため `reject_branch` でゼロコスト破棄すべき `(step_index, branch_id)` 一覧。
    pub reject_branches: Vec<(usize, BranchId)>,
    /// 既に Main へコミット済みのため逆順（末尾から先頭へ）で補償を実行すべき `step_index` 列。
    pub compensate_steps_reverse: Vec<usize>,
}

/// 構造検証および Saga 調停のエラー。
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SagaError {
    #[error("saga must contain at least one step")]
    EmptySteps,
    #[error("duplicate domain '{domain}' in saga steps; each step must target a distinct domain")]
    DuplicateDomain { domain: String },
    #[error("unknown domain '{domain}' is not registered in SagaCoordinator")]
    UnknownDomain { domain: String },
    #[error("step {step} ({domain}) preflight failed: {reason}")]
    PreflightRejected {
        step: usize,
        domain: String,
        reason: String,
    },
    #[error("saga {0:?} was not found")]
    NotFound(SagaId),
    #[error("saga {saga_id:?} cannot transition from current status {status:?}")]
    InvalidState { saga_id: SagaId, status: SagaStatus },
}

/// ステップ列の構造的な妥当性（非空・ドメイン重複なし）を純粋検証する。
pub fn validate_step_specs(specs: &[SagaStepSpec]) -> Result<(), SagaError> {
    if specs.is_empty() {
        return Err(SagaError::EmptySteps);
    }
    let mut seen_domains = BTreeSet::new();
    for spec in specs {
        if !seen_domains.insert(spec.domain.as_str()) {
            return Err(SagaError::DuplicateDomain {
                domain: spec.domain.clone(),
            });
        }
    }
    Ok(())
}

/// 失敗が発生したステップ位置と「失敗ステップ自身が既に Main へコミットされた後（非同期 Effect 失敗等）か」
/// に基づき、破棄すべき `ShadowBranch` と逆順実行すべき補償ステップ列を純粋計算する。
#[must_use]
pub fn plan_failure_recovery(
    step_states: &[SagaStepState],
    failed_step: usize,
    failed_after_main_commit: bool,
) -> RecoveryPlan {
    let mut reject_branches = Vec::new();
    let mut committed_indices = Vec::new();

    for (idx, state) in step_states.iter().enumerate() {
        match state {
            SagaStepState::Staged { branch_id, .. } => {
                if idx == failed_step && failed_after_main_commit {
                    committed_indices.push(idx);
                } else if idx != failed_step {
                    reject_branches.push((idx, *branch_id));
                }
            }
            SagaStepState::Committed { .. } => {
                committed_indices.push(idx);
            }
            SagaStepState::Pending
            | SagaStepState::RolledBackShadow
            | SagaStepState::Compensated { .. }
            | SagaStepState::Failed { .. }
            | SagaStepState::CompensationFailed { .. } => {}
        }
    }

    if failed_after_main_commit && !committed_indices.contains(&failed_step) {
        committed_indices.push(failed_step);
    }
    committed_indices.sort_unstable();
    committed_indices.reverse();

    RecoveryPlan {
        reject_branches,
        compensate_steps_reverse: committed_indices,
    }
}
