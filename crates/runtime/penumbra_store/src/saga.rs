//! 複数 `OsCoreStore` ドメイン間の補償トランザクション調停器（`SagaCoordinator`、ADR-0076）。
//!
//! 異なる `StateDomain` 型を持つ複数の `StoreHandle<D>` を型消去トレイト [`SagaParticipant`] で束ね、
//! 1. **Preflight 検証**: 順方向・補償の両アクションの構文と `CapabilityToken` 権限を事前検証
//! 2. **Phase 1（Shadow Staging）**: 全参加ドメインの `ShadowBranch` へ隔離ステージング（途中失敗時はゼロコスト破棄）
//! 3. **Phase 2（Ordered Commit & Reverse Compensation）**: 承認署名（`ApprovalSigner`）を通した順序コミットと、
//!    コミット／非同期 `Effect` 失敗時の逆順補償アクション自動実行
//!
//! これらをノンブロッキング（ストア間ロックなし）で調停する。

use crate::StoreHandle;
use penumbra_capability::attestation::ApprovalSigner;
use penumbra_capability::env::Environment;
use penumbra_capability::{CapabilityToken, SideEffectLevel};
use penumbra_core::core_types::{Revision, StateDomain};
use penumbra_core::runtime_model::{BranchId, DispatchOutcome, EffectId, StoreError, StoreEvent};
use penumbra_core::saga::{
    SagaError, SagaId, SagaRecord, SagaStatus, SagaStepSpec, SagaStepState, plan_failure_recovery,
    validate_step_specs,
};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

/// Phase 1 で単一ドメインへのステージングに成功した結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StagedStepOutcome {
    pub branch_id: BranchId,
    pub base_revision: Revision,
    pub awaiting_approval: bool,
}

/// Phase 2 で単一ドメインのブランチ承認（および発火した Effect の完了待ち）を終えた結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitStepOutcome {
    /// Main コミット（および Effect がある場合はその成功完了）まで完了。
    Completed {
        revision: Revision,
        effect_id: Option<EffectId>,
    },
    /// ブランチ承認自体が拒否され、Main は変更されていない（例: `RevisionMismatch`, `AttestationRequired`）。
    RejectedBeforeMainCommit { reason: String },
    /// ブランチは Main にコミットされたが、その後に走った非同期 `Effect` が失敗した（当該ステップも補償が必要）。
    EffectFailedAfterMainCommit {
        revision: Revision,
        effect_id: EffectId,
        reason: String,
    },
}

/// 異種 `StoreHandle<D>` を `SagaCoordinator` に登録するための型消去参加者トレイト。
pub trait SagaParticipant: Send + Sync + fmt::Debug {
    fn domain_name(&self) -> &'static str;

    /// MCP ツール名＋引数が型付き `Action` に変換可能であり、かつ `token` が `now_ms` 時点で許可しているか検証する。
    fn preflight_check(
        &self,
        tool_name: &str,
        args: &Value,
        token: &CapabilityToken,
        now_ms: u64,
    ) -> Result<SideEffectLevel, String>;

    /// 順方向アクションを `ShadowBranch` にステージングする（`ReadOnly` は Saga 対象外として拒否）。
    fn stage_forward<'a>(
        &'a self,
        agent_id: &'a str,
        token: &'a CapabilityToken,
        tool_name: &'a str,
        args: &'a Value,
    ) -> Pin<Box<dyn Future<Output = Result<StagedStepOutcome, String>> + Send + 'a>>;

    /// ステージング済み `ShadowBranch` を承認コミットし、非同期 `Effect` がある場合は完了まで待機する。
    fn commit_staged<'a>(
        &'a self,
        approver_user_id: &'a str,
        branch_id: BranchId,
        expected_base_revision: Option<Revision>,
        signer: Option<&'a dyn ApprovalSigner>,
    ) -> Pin<Box<dyn Future<Output = CommitStepOutcome> + Send + 'a>>;

    /// 未コミットの `ShadowBranch` を破棄する。
    fn reject_staged<'a>(
        &'a self,
        user_id: &'a str,
        branch_id: BranchId,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;

    /// 補償アクションを `ShadowBranch` 経由でステージング＆即時承認コミットし、Effect があれば完了まで待機する。
    fn execute_compensation<'a>(
        &'a self,
        agent_id: &'a str,
        token: &'a CapabilityToken,
        approver_user_id: &'a str,
        tool_name: &'a str,
        args: &'a Value,
        signer: Option<&'a dyn ApprovalSigner>,
    ) -> Pin<Box<dyn Future<Output = Result<Revision, String>> + Send + 'a>>;
}

impl<D: StateDomain> SagaParticipant for StoreHandle<D> {
    fn domain_name(&self) -> &'static str {
        D::domain_name()
    }

    fn preflight_check(
        &self,
        tool_name: &str,
        args: &Value,
        token: &CapabilityToken,
        now_ms: u64,
    ) -> Result<SideEffectLevel, String> {
        let normalized = normalize_args(args);
        let action = D::parse_mcp_call(tool_name, normalized)?;
        let meta = D::action_meta(&action);
        if meta.side_effect == SideEffectLevel::ReadOnly {
            return Err(format!(
                "tool '{tool_name}' is ReadOnly; saga steps must be Reversible or Irreversible"
            ));
        }
        if !token.permits_tool(&meta.name, meta.side_effect, now_ms) {
            return Err(format!(
                "capability token does not permit '{}' ({:?})",
                meta.name, meta.side_effect
            ));
        }
        Ok(meta.side_effect)
    }

    fn stage_forward<'a>(
        &'a self,
        agent_id: &'a str,
        token: &'a CapabilityToken,
        tool_name: &'a str,
        args: &'a Value,
    ) -> Pin<Box<dyn Future<Output = Result<StagedStepOutcome, String>> + Send + 'a>> {
        Box::pin(async move {
            let action = D::parse_mcp_call(tool_name, normalize_args(args))?;
            let outcome = self
                .dispatch_agent(agent_id, token.clone(), None, action)
                .await
                .map_err(|e| e.to_string())?;
            let snap = self.snapshot();
            match outcome {
                DispatchOutcome::IsolatedInShadow { branch_id, .. } => {
                    let base_rev = snap
                        .shadow_branches
                        .get(&branch_id)
                        .map_or(snap.revision, |b| b.base_revision);
                    Ok(StagedStepOutcome {
                        branch_id,
                        base_revision: base_rev,
                        awaiting_approval: false,
                    })
                }
                DispatchOutcome::AwaitingApproval { branch_id, .. } => {
                    let base_rev = snap
                        .shadow_branches
                        .get(&branch_id)
                        .map_or(snap.revision, |b| b.base_revision);
                    Ok(StagedStepOutcome {
                        branch_id,
                        base_revision: base_rev,
                        awaiting_approval: true,
                    })
                }
                _ => Err("expected shadow branch staging outcome".to_string()),
            }
        })
    }

    fn commit_staged<'a>(
        &'a self,
        approver_user_id: &'a str,
        branch_id: BranchId,
        expected_base_revision: Option<Revision>,
        signer: Option<&'a dyn ApprovalSigner>,
    ) -> Pin<Box<dyn Future<Output = CommitStepOutcome> + Send + 'a>> {
        Box::pin(async move {
            // Effect 完了イベントを取りこぼさないよう承認送信の前に購読を開始する
            let mut events = self.subscribe_events();
            let approve_res = match signer {
                Some(s) => {
                    self.approve_branch_with_signer(
                        approver_user_id,
                        branch_id,
                        expected_base_revision,
                        s,
                    )
                    .await
                }
                None => {
                    self.approve_branch(approver_user_id, branch_id, expected_base_revision)
                        .await
                }
            };

            let outcome = match approve_res {
                Ok(o) => o,
                Err(err) => {
                    return CommitStepOutcome::RejectedBeforeMainCommit {
                        reason: err.to_string(),
                    };
                }
            };

            match outcome {
                DispatchOutcome::Approved {
                    revision,
                    dispatched_effect: None,
                    ..
                } => CommitStepOutcome::Completed {
                    revision,
                    effect_id: None,
                },
                DispatchOutcome::Approved {
                    revision,
                    dispatched_effect: Some(effect_id),
                    ..
                } => match wait_for_effect(&mut events, effect_id).await {
                    Ok(final_rev) => CommitStepOutcome::Completed {
                        revision: final_rev,
                        effect_id: Some(effect_id),
                    },
                    Err(reason) => CommitStepOutcome::EffectFailedAfterMainCommit {
                        revision,
                        effect_id,
                        reason,
                    },
                },
                _ => CommitStepOutcome::RejectedBeforeMainCommit {
                    reason: "unexpected approve outcome".to_string(),
                },
            }
        })
    }

    fn reject_staged<'a>(
        &'a self,
        user_id: &'a str,
        branch_id: BranchId,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            match self.reject_branch(user_id, branch_id).await {
                Ok(_) | Err(StoreError::BranchNotFound(_)) => Ok(()),
                Err(e) => Err(e.to_string()),
            }
        })
    }

    fn execute_compensation<'a>(
        &'a self,
        agent_id: &'a str,
        token: &'a CapabilityToken,
        approver_user_id: &'a str,
        tool_name: &'a str,
        args: &'a Value,
        signer: Option<&'a dyn ApprovalSigner>,
    ) -> Pin<Box<dyn Future<Output = Result<Revision, String>> + Send + 'a>> {
        Box::pin(async move {
            let staged = self
                .stage_forward(agent_id, token, tool_name, args)
                .await
                .map_err(|e| format!("compensation staging failed: {e}"))?;
            match self
                .commit_staged(approver_user_id, staged.branch_id, None, signer)
                .await
            {
                CommitStepOutcome::Completed { revision, .. } => Ok(revision),
                CommitStepOutcome::RejectedBeforeMainCommit { reason } => {
                    let _ = self.reject_staged(approver_user_id, staged.branch_id).await;
                    Err(format!("compensation commit rejected: {reason}"))
                }
                CommitStepOutcome::EffectFailedAfterMainCommit { reason, .. } => {
                    Err(format!("compensation async effect failed: {reason}"))
                }
            }
        })
    }
}

fn normalize_args(args: &Value) -> Value {
    if args.is_null() {
        Value::Object(serde_json::Map::new())
    } else {
        args.clone()
    }
}

async fn wait_for_effect(
    events: &mut broadcast::Receiver<StoreEvent>,
    target_id: EffectId,
) -> Result<Revision, String> {
    loop {
        match events.recv().await {
            Ok(StoreEvent::EffectCompleted {
                effect_id,
                new_revision,
            }) if effect_id == target_id => {
                return Ok(new_revision);
            }
            Ok(StoreEvent::EffectFailed { effect_id, error }) if effect_id == target_id => {
                return Err(error);
            }
            Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => {
                return Err("store event channel closed while awaiting effect".to_string());
            }
        }
    }
}

#[derive(Debug, Clone)]
struct SagaEntry {
    record: SagaRecord,
    token: CapabilityToken,
}

/// 複数の独立した `OsCoreStore` ドメインを跨いで Saga トランザクションを調停するコーディネータ。
#[derive(Clone)]
pub struct SagaCoordinator {
    env: Environment,
    participants: Arc<BTreeMap<String, Arc<dyn SagaParticipant>>>,
    sagas: Arc<Mutex<HashMap<SagaId, SagaEntry>>>,
}

impl fmt::Debug for SagaCoordinator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let domains: Vec<&String> = self.participants.keys().collect();
        f.debug_struct("SagaCoordinator")
            .field("domains", &domains)
            .finish_non_exhaustive()
    }
}

impl SagaCoordinator {
    #[must_use]
    pub fn new(env: Environment) -> Self {
        Self {
            env,
            participants: Arc::new(BTreeMap::new()),
            sagas: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// 参加ドメインの `StoreHandle<D>`（または任意の [`SagaParticipant`]）を登録する。
    #[must_use]
    pub fn with_participant(mut self, participant: Arc<dyn SagaParticipant>) -> Self {
        let mut map = (*self.participants).clone();
        map.insert(participant.domain_name().to_string(), participant);
        self.participants = Arc::new(map);
        self
    }

    /// 型付き `StoreHandle<D>` を直接登録するヘルパー。
    #[must_use]
    pub fn with_store<D: StateDomain>(self, store: StoreHandle<D>) -> Self {
        self.with_participant(Arc::new(store))
    }

    /// 指定された `SagaId` の現在スナップショットを取得する。
    #[must_use]
    pub fn get_saga(&self, saga_id: SagaId) -> Option<SagaRecord> {
        let guard = self
            .sagas
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.get(&saga_id).map(|e| e.record.clone())
    }

    /// **Phase 1（Shadow Staging）**:
    /// 全ステップの順方向・補償アクションを事前検証した後、各ドメインの `ShadowBranch` に隔離ステージングする。
    /// 途中で失敗した場合はステージング済みの先行 `ShadowBranch` をすべて破棄し、`AbortedCleanly` を返す。
    pub async fn stage_saga(
        &self,
        agent_id: impl Into<String>,
        token: CapabilityToken,
        specs: Vec<SagaStepSpec>,
    ) -> Result<SagaRecord, SagaError> {
        validate_step_specs(&specs)?;
        let agent_id = agent_id.into();
        let now_ms = self.env.now_ms();

        // 1. 全参加ドメインの存在確認と順方向・補償両方の Preflight 権限検証
        let mut resolved_participants = Vec::with_capacity(specs.len());
        for (idx, spec) in specs.iter().enumerate() {
            let Some(participant) = self.participants.get(&spec.domain) else {
                return Err(SagaError::UnknownDomain {
                    domain: spec.domain.clone(),
                });
            };
            participant
                .preflight_check(&spec.forward_tool, &spec.forward_args, &token, now_ms)
                .map_err(|reason| SagaError::PreflightRejected {
                    step: idx,
                    domain: spec.domain.clone(),
                    reason: format!("forward '{}': {reason}", spec.forward_tool),
                })?;
            participant
                .preflight_check(
                    &spec.compensation_tool,
                    &spec.compensation_args,
                    &token,
                    now_ms,
                )
                .map_err(|reason| SagaError::PreflightRejected {
                    step: idx,
                    domain: spec.domain.clone(),
                    reason: format!("compensation '{}': {reason}", spec.compensation_tool),
                })?;
            resolved_participants.push(Arc::clone(participant));
        }

        let saga_id = SagaId::generate(self.env.entropy.as_ref());
        let mut step_states = vec![SagaStepState::Pending; specs.len()];
        let mut any_awaiting_approval = false;

        // 2. 順番に ShadowBranch へステージング
        for (idx, (spec, participant)) in specs.iter().zip(&resolved_participants).enumerate() {
            match participant
                .stage_forward(&agent_id, &token, &spec.forward_tool, &spec.forward_args)
                .await
            {
                Ok(staged) => {
                    if staged.awaiting_approval {
                        any_awaiting_approval = true;
                    }
                    step_states[idx] = SagaStepState::Staged {
                        branch_id: staged.branch_id,
                        base_revision: staged.base_revision,
                        awaiting_approval: staged.awaiting_approval,
                    };
                }
                Err(err_msg) => {
                    step_states[idx] = SagaStepState::Failed {
                        reason: err_msg.clone(),
                    };
                    let plan = plan_failure_recovery(&step_states, idx, false);
                    for (r_idx, branch_id) in plan.reject_branches {
                        let _ = resolved_participants[r_idx]
                            .reject_staged(&agent_id, branch_id)
                            .await;
                        step_states[r_idx] = SagaStepState::RolledBackShadow;
                    }
                    let record = SagaRecord {
                        saga_id,
                        agent_id,
                        status: SagaStatus::AbortedCleanly {
                            reason: format!(
                                "staging failed at step {idx} ({}): {err_msg}",
                                spec.domain
                            ),
                        },
                        specs,
                        step_states,
                        compensated_domains: Vec::new(),
                    };
                    self.store_entry(saga_id, record.clone(), token);
                    return Ok(record);
                }
            }
        }

        let status = if any_awaiting_approval {
            SagaStatus::AwaitingApproval
        } else {
            SagaStatus::StagedReady
        };
        let record = SagaRecord {
            saga_id,
            agent_id,
            status,
            specs,
            step_states,
            compensated_domains: Vec::new(),
        };
        self.store_entry(saga_id, record.clone(), token);
        Ok(record)
    }

    /// **Phase 2（Ordered Commit & Reverse Compensation）**:
    /// ステージング済みの全ドメインを順番に承認コミットする。
    /// いずれかのステップのコミットまたは非同期 `Effect` が失敗した場合、未コミットブランチを破棄し、
    /// 先行コミット済みステップの補償アクションを逆順で実行する。
    pub async fn commit_saga(
        &self,
        saga_id: SagaId,
        approver_user_id: impl Into<String>,
        signer: Option<&dyn ApprovalSigner>,
    ) -> Result<SagaRecord, SagaError> {
        let approver_user_id = approver_user_id.into();
        let entry = self.take_communicable_entry(saga_id)?;
        let SagaEntry { mut record, token } = entry;

        let mut participants = Vec::with_capacity(record.specs.len());
        for spec in &record.specs {
            let Some(p) = self.participants.get(&spec.domain) else {
                return Err(SagaError::UnknownDomain {
                    domain: spec.domain.clone(),
                });
            };
            participants.push(Arc::clone(p));
        }

        for idx in 0..record.specs.len() {
            let SagaStepState::Staged {
                branch_id,
                base_revision: base_rev,
                ..
            } = record.step_states[idx]
            else {
                continue;
            };
            let expected_rev = record.specs[idx].pin_base_revision.then_some(base_rev);

            match participants[idx]
                .commit_staged(&approver_user_id, branch_id, expected_rev, signer)
                .await
            {
                CommitStepOutcome::Completed {
                    revision,
                    effect_id,
                } => {
                    record.step_states[idx] = SagaStepState::Committed {
                        revision,
                        effect_id,
                    };
                }
                CommitStepOutcome::RejectedBeforeMainCommit { reason } => {
                    // 当該ステップの ShadowBranch がまだ残っていれば破棄してから逆順補償へ進む
                    let _ = participants[idx]
                        .reject_staged(&approver_user_id, branch_id)
                        .await;
                    record.step_states[idx] = SagaStepState::Failed {
                        reason: reason.clone(),
                    };
                    self.unwind_and_compensate(
                        &mut record,
                        &participants,
                        &token,
                        &approver_user_id,
                        signer,
                        idx,
                        false,
                        reason,
                    )
                    .await;
                    self.store_entry(saga_id, record.clone(), token);
                    return Ok(record);
                }
                CommitStepOutcome::EffectFailedAfterMainCommit {
                    revision,
                    effect_id,
                    reason,
                } => {
                    // Main には既に状態変更が乗っているため、このステップ自身も逆順補償の対象に含める
                    record.step_states[idx] = SagaStepState::Committed {
                        revision,
                        effect_id: Some(effect_id),
                    };
                    self.unwind_and_compensate(
                        &mut record,
                        &participants,
                        &token,
                        &approver_user_id,
                        signer,
                        idx,
                        true,
                        reason,
                    )
                    .await;
                    self.store_entry(saga_id, record.clone(), token);
                    return Ok(record);
                }
            }
        }

        record.status = SagaStatus::Completed;
        self.store_entry(saga_id, record.clone(), token);
        Ok(record)
    }

    /// ステージング済み（コミット前）の Saga を人間が一括却下し、全参加ドメインの `ShadowBranch` を破棄する。
    pub async fn abort_saga(
        &self,
        saga_id: SagaId,
        user_id: impl Into<String>,
        reason: impl Into<String>,
    ) -> Result<SagaRecord, SagaError> {
        let user_id = user_id.into();
        let reason = reason.into();
        let SagaEntry { mut record, token } = self.take_communicable_entry(saga_id)?;

        for (idx, spec) in record.specs.iter().enumerate() {
            if let SagaStepState::Staged { branch_id, .. } = record.step_states[idx]
                && let Some(participant) = self.participants.get(&spec.domain)
            {
                let _ = participant.reject_staged(&user_id, branch_id).await;
                record.step_states[idx] = SagaStepState::RolledBackShadow;
            }
        }
        record.status = SagaStatus::AbortedCleanly { reason };
        self.store_entry(saga_id, record.clone(), token);
        Ok(record)
    }

    #[allow(clippy::too_many_arguments)]
    async fn unwind_and_compensate(
        &self,
        record: &mut SagaRecord,
        participants: &[Arc<dyn SagaParticipant>],
        token: &CapabilityToken,
        approver_user_id: &str,
        signer: Option<&dyn ApprovalSigner>,
        failed_step: usize,
        failed_after_main_commit: bool,
        failure_reason: String,
    ) {
        let plan =
            plan_failure_recovery(&record.step_states, failed_step, failed_after_main_commit);

        // 1. 未コミットの後続 ShadowBranch をゼロコスト破棄
        for (r_idx, branch_id) in plan.reject_branches {
            let _ = participants[r_idx]
                .reject_staged(approver_user_id, branch_id)
                .await;
            record.step_states[r_idx] = SagaStepState::RolledBackShadow;
        }

        // 2. コミット済みステップを厳密な逆順で補償実行
        for comp_idx in plan.compensate_steps_reverse {
            let spec = &record.specs[comp_idx];
            match participants[comp_idx]
                .execute_compensation(
                    &record.agent_id,
                    token,
                    approver_user_id,
                    &spec.compensation_tool,
                    &spec.compensation_args,
                    signer,
                )
                .await
            {
                Ok(comp_rev) => {
                    record.step_states[comp_idx] =
                        SagaStepState::Compensated { revision: comp_rev };
                    record.compensated_domains.push(spec.domain.clone());
                }
                Err(comp_err) => {
                    record.step_states[comp_idx] = SagaStepState::CompensationFailed {
                        reason: comp_err.clone(),
                    };
                    record.status = SagaStatus::CompensationFailed {
                        failed_step,
                        compensation_step: comp_idx,
                        reason: format!(
                            "step {failed_step} failed ({failure_reason}); compensation at step {comp_idx} ({}) also failed: {comp_err}",
                            spec.domain
                        ),
                    };
                    return;
                }
            }
        }

        record.status = SagaStatus::AbortedAndCompensated {
            failed_step,
            reason: failure_reason,
        };
    }

    fn store_entry(&self, saga_id: SagaId, record: SagaRecord, token: CapabilityToken) {
        let mut guard = self
            .sagas
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.insert(saga_id, SagaEntry { record, token });
    }

    fn take_communicable_entry(&self, saga_id: SagaId) -> Result<SagaEntry, SagaError> {
        let guard = self
            .sagas
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = guard.get(&saga_id) else {
            return Err(SagaError::NotFound(saga_id));
        };
        if !matches!(
            entry.record.status,
            SagaStatus::StagedReady | SagaStatus::AwaitingApproval
        ) {
            return Err(SagaError::InvalidState {
                saga_id,
                status: entry.record.status.clone(),
            });
        }
        Ok(entry.clone())
    }
}
