//! Penumbra の純粋コアモデル（ADR-0030）。
//!
//! `StateDomain` 契約・状態差分・HLC・`ShadowBranch` / `Snapshot` などのランタイムモデル、
//! 動的リスク評価ポリシーを提供する。非同期ランタイム（tokio）・I/O・描画系に依存せず、
//! 不変条件 §0-2（純粋・決定論的な状態遷移）をクレート境界で保証する。

// マクロ生成コード（`penumbra_ui_macros`）が `::penumbra_core::SideEffectLevel` で参照できるよう再エクスポートする（ADR-0032）。
pub use penumbra_capability::SideEffectLevel;

pub mod approval;
pub mod conflict;
pub mod core_types;
pub mod history;
pub mod ledger;
pub mod merkle;
pub mod replication;
pub mod risk;
pub mod runtime_model;
pub mod saga;

pub use approval::{
    AcceptancePolicy, ApprovalLimits, ApprovalProof, ApprovalRecord, ApprovalRequirement,
    ApproverKind, LimitBreach, PolicyEvaluationRecord, PolicyVerdict,
};

pub use ledger::{BranchDecision, DecisionEntry, DecisionLedger, LedgerRecord};

pub use conflict::{
    ConflictReport, ConflictSide, LocalStamp, MergeReport, RemoteAdmission, StampedAction,
    hlc_order_key, origin_label, resolve_concurrent,
};
pub use core_types::{
    ActionMeta, DiffEntry, DiffKind, HlcTimestamp, McpToolSpec, Revision, StateDiff, StateDomain,
    TransitionOutput, ViewNodeIr,
};
pub use history::{CommitMeta, CommitOrigin, Provenance};
pub use merkle::{MerkleDiff, MerkleIndex, MerkleLeaf, MerkleProof, MerkleSibling};
pub use replication::{MainChange, ReplicaApply, ReplicaSnapshot, ReplicationDelta, StoreRole};
pub use risk::{
    RiskAssessment, RiskDecision, RiskEvalContext, RiskEvaluator, RiskFactor, RiskPolicy,
};
pub use runtime_model::{
    BranchId, BranchStatus, DispatchOutcome, EffectId, Origin, PendingEffect, ShadowBranch,
    Snapshot, StoreError, StoreEvent,
};
pub use saga::{
    RecoveryPlan, SagaError, SagaId, SagaRecord, SagaStatus, SagaStepSpec, SagaStepState,
    plan_failure_recovery, validate_step_specs,
};
