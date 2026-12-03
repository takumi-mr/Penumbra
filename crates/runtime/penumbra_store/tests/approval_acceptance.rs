//! Acceptance policy: who may approve which branch, and how much
//! (`feat/approval-acceptance-policy`, ADR-0061 §1 / ADR-0088).
//! tokio ランタイムを使うため Miri 非対象。

use penumbra_capability::env::{Environment, ManualClock};
use penumbra_capability::{
    ACTION_APPROVE_BRANCH, ACTION_REJECT_BRANCH, CapabilityAuthority, CapabilityManifest,
    CapabilityToken, SideEffectLevel,
};
use penumbra_core::approval::{
    AcceptancePolicy, ApprovalLimits, ApproverKind, PolicyEvaluationRecord, PolicyVerdict,
};
use penumbra_core::runtime_model::{BranchId, DispatchOutcome, StoreError};
use penumbra_demo::{WorkspaceAction, WorkspaceDomain};
use penumbra_store::{OsCoreStore, StoreConfig, StoreHandle};
use std::sync::Arc;
use tokio::task::JoinHandle;

const ALICE: &str = "alice";
const WORKER: &str = "worker-1";
const SUPERVISOR: &str = "supervisor-1";

struct Harness {
    clock: Arc<ManualClock>,
    store: StoreHandle<WorkspaceDomain>,
    handle: JoinHandle<()>,
    worker_token: CapabilityToken,
    supervisor_token: CapabilityToken,
}

impl Harness {
    fn boot(acceptance_policy: AcceptancePolicy) -> Self {
        let (env, clock) = Environment::deterministic(1, 1_700_000_000_000);
        let auth = Arc::new(CapabilityAuthority::new_ephemeral("kernel", env));
        let (store, handle) = OsCoreStore::<WorkspaceDomain>::spawn_with_config(
            auth.clone(),
            1,
            64,
            StoreConfig {
                acceptance_policy,
                ..StoreConfig::default()
            },
        );
        let worker_token = auth.approve_manifest(&CapabilityManifest {
            task_name: "worker".to_string(),
            justification: "edit workspace".to_string(),
            requested_subject: WORKER.to_string(),
            requested_actions: ["*"].into_iter().map(String::from).collect(),
            resource_prefix: "/workspace".to_string(),
            max_side_effect: SideEffectLevel::Irreversible,
            ttl_ms: 600_000,
            max_effect_budget: 50,
        });
        let supervisor_token = auth.approve_manifest(&CapabilityManifest {
            task_name: "supervisor".to_string(),
            justification: "review reversible branches".to_string(),
            requested_subject: SUPERVISOR.to_string(),
            requested_actions: [ACTION_APPROVE_BRANCH, ACTION_REJECT_BRANCH]
                .into_iter()
                .map(String::from)
                .collect(),
            resource_prefix: "/workspace".to_string(),
            max_side_effect: SideEffectLevel::Reversible,
            ttl_ms: 600_000,
            max_effect_budget: 50,
        });
        Self {
            clock,
            store,
            handle,
            worker_token,
            supervisor_token,
        }
    }

    async fn stage(&self, branch_id: Option<BranchId>, action: WorkspaceAction) -> BranchId {
        match self
            .store
            .dispatch_agent(WORKER, self.worker_token.clone(), branch_id, action)
            .await
            .expect("stage action")
        {
            DispatchOutcome::IsolatedInShadow { branch_id, .. }
            | DispatchOutcome::AwaitingApproval { branch_id, .. } => branch_id,
            other => panic!("expected a shadow branch outcome, got {other:?}"),
        }
    }

    /// Risk 15.
    async fn stage_task(&self, id: &str) -> BranchId {
        self.stage(
            None,
            WorkspaceAction::AddTask {
                id: id.to_string(),
                title: "task".to_string(),
                priority: 1,
            },
        )
        .await
    }

    /// Risk 30.
    async fn stage_lock(&self) -> BranchId {
        self.stage(None, WorkspaceAction::SetWorkspaceLock { locked: true })
            .await
    }

    fn eval(&self, branch_id: BranchId, verdict: PolicyVerdict) -> PolicyEvaluationRecord {
        let snap = self.store.snapshot();
        let branch = snap.shadow_branches.get(&branch_id).expect("branch");
        PolicyEvaluationRecord {
            policy_id: "supervisor-policy".to_string(),
            policy_version: "1.0.0".to_string(),
            inputs_digest: branch.evaluation_digest().expect("digest"),
            verdict,
            rationale: "checked the diff".to_string(),
        }
    }

    async fn agent_approves(
        &self,
        branch_id: BranchId,
    ) -> Result<DispatchOutcome<WorkspaceDomain>, StoreError> {
        let eval = self.eval(branch_id, PolicyVerdict::Approve);
        self.store
            .approve_branch_as_agent(
                SUPERVISOR,
                self.supervisor_token.clone(),
                branch_id,
                None,
                eval,
            )
            .await
    }

    async fn shutdown(self) {
        self.store.shutdown().await;
        let _ = self.handle.await;
    }
}

fn tiered(agent_only_max_risk: u8, agent_then_human_max_risk: u8) -> AcceptancePolicy {
    AcceptancePolicy {
        agent_only_max_risk,
        agent_then_human_max_risk,
        limits: ApprovalLimits::default(),
    }
}

fn limited(limits: ApprovalLimits) -> AcceptancePolicy {
    AcceptancePolicy {
        limits,
        ..AcceptancePolicy::default()
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn low_risk_branches_need_only_an_agent_and_a_human_may_still_approve() {
    let h = Harness::boot(tiered(20, 50));

    let by_agent = h.stage_task("T-1").await;
    let outcome = h.agent_approves(by_agent).await.expect("agent suffices");
    assert!(matches!(outcome, DispatchOutcome::Approved { .. }));
    assert!(h.store.snapshot().main_state.tasks.contains_key("T-1"));

    let by_human = h.stage_task("T-2").await;
    h.store
        .approve_branch(ALICE, by_human, None)
        .await
        .expect("a human may always approve a branch an agent could");
    assert!(h.store.snapshot().main_state.tasks.contains_key("T-2"));

    h.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn mid_risk_branches_need_the_agent_then_a_human() {
    let h = Harness::boot(tiered(20, 50));
    let branch = h.stage_lock().await;

    // A human cannot go first.
    let err = h
        .store
        .approve_branch(ALICE, branch, None)
        .await
        .expect_err("the agent review comes first");
    assert!(matches!(err, StoreError::AgentApprovalRequired(b) if b == branch));

    // The agent's approval is recorded but does not commit.
    let outcome = h.agent_approves(branch).await.expect("agent approves");
    assert!(matches!(
        outcome,
        DispatchOutcome::ApprovalRecorded {
            branch_id,
            awaiting: ApproverKind::Human,
        } if branch_id == branch
    ));
    let snap = h.store.snapshot();
    assert!(!snap.main_state.workspace_locked, "not committed yet");
    assert!(snap.shadow_branches.contains_key(&branch));

    // A second agent approval is refused: one is already on file.
    let err = h
        .agent_approves(branch)
        .await
        .expect_err("already recorded");
    assert!(matches!(err, StoreError::ApprovalProofRejected(_)));

    // The human's approval completes it.
    let outcome = h
        .store
        .approve_branch(ALICE, branch, None)
        .await
        .expect("human completes the pair");
    assert!(matches!(outcome, DispatchOutcome::Approved { .. }));
    assert!(h.store.snapshot().main_state.workspace_locked);

    h.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn an_agent_approval_goes_stale_when_the_branch_changes() {
    let h = Harness::boot(tiered(10, 50));
    let branch = h.stage_task("T-77").await; // risk 15: the pair
    h.agent_approves(branch).await.expect("agent approves");

    // The worker adds another action after the review.
    h.stage(
        Some(branch),
        WorkspaceAction::AddTask {
            id: "T-9".to_string(),
            title: "sneaked in".to_string(),
            priority: 1,
        },
    )
    .await;

    let err = h
        .store
        .approve_branch(ALICE, branch, None)
        .await
        .expect_err("the reviewed state is gone");
    assert!(matches!(&err, StoreError::ApprovalProofRejected(m) if m.contains("stale")));
    assert!(!h.store.snapshot().main_state.tasks.contains_key("T-77"));

    h.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn high_risk_branches_refuse_agent_proofs() {
    let h = Harness::boot(tiered(10, 20));
    let branch = h.stage_lock().await; // risk 30 > 20

    let err = h.agent_approves(branch).await.expect_err("human only");
    assert!(matches!(err, StoreError::HumanApprovalRequired));

    h.store
        .approve_branch(ALICE, branch, None)
        .await
        .expect("a human approves alone");
    assert!(h.store.snapshot().main_state.workspace_locked);

    h.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn the_branchs_own_agent_cannot_approve_even_as_a_human() {
    let h = Harness::boot(AcceptancePolicy::default());
    let branch = h.stage_task("T-1").await;

    let err = h
        .store
        .approve_branch(WORKER, branch, None)
        .await
        .expect_err("self-approval");
    assert!(matches!(&err, StoreError::ApprovalProofRejected(m) if m.contains("self-approval")));
    assert!(h.store.snapshot().shadow_branches.contains_key(&branch));

    h.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn a_token_may_approve_only_so_many_branches() {
    let h = Harness::boot(limited(ApprovalLimits {
        max_per_token: Some(2),
        ..ApprovalLimits::default()
    }));

    for id in ["T-1", "T-2"] {
        let branch = h.stage_task(id).await;
        h.agent_approves(branch).await.expect("within the cap");
    }
    let third = h.stage_task("T-3").await;
    let err = h.agent_approves(third).await.expect_err("cap reached");
    assert!(matches!(err, StoreError::ApprovalLimitExceeded { .. }));
    assert!(!h.store.snapshot().main_state.tasks.contains_key("T-3"));

    // A human is not subject to the token cap.
    h.store
        .approve_branch(ALICE, third, None)
        .await
        .expect("humans are not capped");

    h.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn approvals_are_rate_limited_per_window_and_failures_do_not_count() {
    let h = Harness::boot(limited(ApprovalLimits {
        max_per_window: Some(1),
        window_ms: 1_000,
        ..ApprovalLimits::default()
    }));

    // A refused approval (verdict is not Approve) uses none of the allowance.
    let first = h.stage_task("T-1").await;
    let reject = h.eval(first, PolicyVerdict::Reject);
    h.store
        .approve_branch_as_agent(SUPERVISOR, h.supervisor_token.clone(), first, None, reject)
        .await
        .expect_err("a Reject verdict does not approve");
    h.agent_approves(first).await.expect("first in the window");

    let second = h.stage_task("T-2").await;
    let err = h.agent_approves(second).await.expect_err("window is full");
    assert!(matches!(err, StoreError::ApprovalLimitExceeded { .. }));

    h.clock.advance(1_001);
    h.agent_approves(second)
        .await
        .expect("the window has moved on");
    assert!(h.store.snapshot().main_state.tasks.contains_key("T-2"));

    h.shutdown().await;
}
