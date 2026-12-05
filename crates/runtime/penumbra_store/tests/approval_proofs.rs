//! Typed approval proofs (`feat/approval-proofs`, ADR-0061 §1 / ADR-0086).
//! tokio ランタイムと P-256 演算を使うため Miri 非対象。

use penumbra_capability::attestation::{ApprovalSigner, DeviceRegistry};
use penumbra_capability::env::{Environment, ManualClock};
use penumbra_capability::{
    ACTION_APPROVE_BRANCH, ACTION_REJECT_BRANCH, CapabilityAuthority, CapabilityError,
    CapabilityManifest, CapabilityToken, Caveat, SideEffectLevel,
};
use penumbra_core::approval::{ApprovalProof, PolicyEvaluationRecord, PolicyVerdict};
use penumbra_core::risk::RiskPolicy;
use penumbra_core::runtime_model::{
    BranchId, BranchStatus, DispatchOutcome, StoreError, StoreEvent,
};
use penumbra_demo::{WorkspaceAction, WorkspaceDomain};
use penumbra_hal::signer::SoftwareSigner;
use penumbra_store::{OsCoreStore, StoreConfig, StoreHandle};
use std::collections::BTreeSet;
use std::sync::Arc;
use tokio::task::JoinHandle;

const ALICE: &str = "alice";
const WORKER: &str = "worker-1";
const SUPERVISOR: &str = "supervisor-1";

struct Harness {
    auth: Arc<CapabilityAuthority>,
    clock: Arc<ManualClock>,
    store: StoreHandle<WorkspaceDomain>,
    handle: JoinHandle<()>,
    worker_token: CapabilityToken,
    supervisor_token: CapabilityToken,
}

impl Harness {
    fn boot(
        policy: RiskPolicy,
        devices: &[(&str, &SoftwareSigner)],
        supervisor_budget: u32,
    ) -> Self {
        let (env, clock) = Environment::deterministic(1, 1_700_000_000_000);
        let auth = Arc::new(CapabilityAuthority::new_ephemeral("kernel", env));
        let mut approval_devices = DeviceRegistry::new();
        for (user, signer) in devices {
            approval_devices
                .register_signer(*user, *signer)
                .expect("register signer");
        }
        let (store, handle) = OsCoreStore::<WorkspaceDomain>::spawn_with_config(
            auth.clone(),
            1,
            64,
            StoreConfig {
                risk_policy: policy,
                approval_devices,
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
            ttl_ms: 60_000,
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
            ttl_ms: 60_000,
            max_effect_budget: supervisor_budget,
        });
        Self {
            auth,
            clock,
            store,
            handle,
            worker_token,
            supervisor_token,
        }
    }

    async fn stage_action(&self, branch_id: Option<BranchId>, action: WorkspaceAction) -> BranchId {
        match self
            .store
            .dispatch_agent(WORKER, self.worker_token.clone(), branch_id, action)
            .await
            .expect("stage action")
        {
            DispatchOutcome::IsolatedInShadow { branch_id, .. }
            | DispatchOutcome::AwaitingApproval { branch_id, .. } => branch_id,
            other => panic!("expected shadow branch outcome, got {other:?}"),
        }
    }

    fn eval_for(&self, branch_id: BranchId, verdict: PolicyVerdict) -> PolicyEvaluationRecord {
        let snap = self.store.snapshot();
        let branch = snap.shadow_branches.get(&branch_id).expect("branch");
        let digest = branch.evaluation_digest().expect("digest");
        PolicyEvaluationRecord {
            policy_id: "supervisor-policy".to_string(),
            policy_version: "1.0.0".to_string(),
            inputs_digest: digest,
            verdict,
            rationale: "checked diff and risk factors".to_string(),
        }
    }

    async fn shutdown(self) {
        self.store.shutdown().await;
        let _ = self.handle.await;
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime and P-256 arithmetic")]
async fn supervisor_agent_approves_active_and_escalated_reversible_branches_with_budget() {
    let policy = RiskPolicy {
        escalate_threshold: 25,
        ..RiskPolicy::default()
    };
    let h = Harness::boot(policy, &[], 2);

    // 1. Active reversible branch (risk 15 < 25)
    let active_branch = h
        .stage_action(
            None,
            WorkspaceAction::AddTask {
                id: "T-2".to_string(),
                title: "active task".to_string(),
                priority: 2,
            },
        )
        .await;
    assert_eq!(
        h.store
            .snapshot()
            .shadow_branches
            .get(&active_branch)
            .expect("branch")
            .status,
        BranchStatus::Active
    );
    let eval1 = h.eval_for(active_branch, PolicyVerdict::Approve);
    h.store
        .approve_branch_as_agent(
            SUPERVISOR,
            h.supervisor_token.clone(),
            active_branch,
            None,
            eval1,
        )
        .await
        .expect("supervisor approves active branch");
    assert!(h.store.snapshot().main_state.tasks.contains_key("T-2"));

    // 2. Risk-escalated reversible branch (SetWorkspaceLock risk 30 >= 25)
    let escalated_branch = h
        .stage_action(None, WorkspaceAction::SetWorkspaceLock { locked: true })
        .await;
    assert_eq!(
        h.store
            .snapshot()
            .shadow_branches
            .get(&escalated_branch)
            .expect("branch")
            .status,
        BranchStatus::AwaitingApproval
    );
    let eval2 = h.eval_for(escalated_branch, PolicyVerdict::Approve);
    h.store
        .approve_branch_as_agent(
            SUPERVISOR,
            h.supervisor_token.clone(),
            escalated_branch,
            None,
            eval2,
        )
        .await
        .expect("supervisor approves escalated reversible branch");
    assert!(h.store.snapshot().main_state.workspace_locked);

    // Unlock as human and check that supervisor's budget (2) is now exhausted.
    h.store
        .dispatch_human(ALICE, WorkspaceAction::SetWorkspaceLock { locked: false })
        .await
        .expect("unlock");
    let third_branch = h
        .stage_action(
            None,
            WorkspaceAction::AddTask {
                id: "T-3".to_string(),
                title: "over budget".to_string(),
                priority: 1,
            },
        )
        .await;
    let eval3 = h.eval_for(third_branch, PolicyVerdict::Approve);
    let err = h
        .store
        .approve_branch_as_agent(
            SUPERVISOR,
            h.supervisor_token.clone(),
            third_branch,
            None,
            eval3,
        )
        .await
        .expect_err("budget exhausted");
    assert!(matches!(
        err,
        StoreError::CapabilityDenied(CapabilityError::BudgetExceeded { .. })
    ));

    h.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime and P-256 arithmetic")]
async fn invariant_4_rejects_agent_proof_on_irreversible_branch_even_with_irreversible_token() {
    let alice = SoftwareSigner::generate().expect("signer");
    let h = Harness::boot(RiskPolicy::default(), &[(ALICE, &alice)], 10);

    h.store
        .dispatch_human(
            ALICE,
            WorkspaceAction::SetReleaseNote {
                note: "ready".to_string(),
            },
        )
        .await
        .expect("release note");

    let branch = h
        .stage_action(
            None,
            WorkspaceAction::PublishRelease {
                version: "1.0.0".to_string(),
                target_endpoint: "https://release.penumbra.local".to_string(),
            },
        )
        .await;

    let irrev_sup_token = h.auth.approve_manifest(&CapabilityManifest {
        task_name: "overpowered-supervisor".to_string(),
        justification: "test invariant 4".to_string(),
        requested_subject: SUPERVISOR.to_string(),
        requested_actions: [ACTION_APPROVE_BRANCH.to_string()].into_iter().collect(),
        resource_prefix: "/workspace".to_string(),
        max_side_effect: SideEffectLevel::Irreversible,
        ttl_ms: 60_000,
        max_effect_budget: 10,
    });
    let eval = h.eval_for(branch, PolicyVerdict::Approve);
    let err = h
        .store
        .approve_branch_as_agent(SUPERVISOR, irrev_sup_token, branch, None, eval)
        .await
        .expect_err("agent cannot approve irreversible branch");
    assert!(matches!(err, StoreError::HumanApprovalRequired), "{err:?}");

    // Human with registered device signature can still commit it.
    let mut events = h.store.subscribe_events();
    let outcome = h
        .store
        .approve_branch_with_signer(ALICE, branch, None, &alice)
        .await
        .expect("human commits irreversible branch");
    let DispatchOutcome::Approved {
        dispatched_effect: Some(effect_id),
        ..
    } = outcome
    else {
        panic!("expected Approved with dispatched effect, got {outcome:?}");
    };
    while let Ok(ev) = events.recv().await {
        if matches!(ev, StoreEvent::EffectCompleted { effect_id: eid, .. } if eid == effect_id) {
            break;
        }
    }
    assert_eq!(h.store.snapshot().main_state.published_releases.len(), 1);
    h.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime and P-256 arithmetic")]
async fn wildcard_worker_token_and_self_approval_are_rejected() {
    let h = Harness::boot(RiskPolicy::default(), &[], 10);
    let branch = h
        .stage_action(
            None,
            WorkspaceAction::AddTask {
                id: "T-self".to_string(),
                title: "self".to_string(),
                priority: 1,
            },
        )
        .await;
    let eval = h.eval_for(branch, PolicyVerdict::Approve);

    // 1. Same agent_id trying to approve its own branch is rejected.
    let same_agent_approver = h.auth.approve_manifest(&CapabilityManifest {
        task_name: "self".to_string(),
        justification: "self".to_string(),
        requested_subject: WORKER.to_string(),
        requested_actions: [ACTION_APPROVE_BRANCH.to_string()].into_iter().collect(),
        resource_prefix: "/workspace".to_string(),
        max_side_effect: SideEffectLevel::Reversible,
        ttl_ms: 60_000,
        max_effect_budget: 5,
    });
    let err_same_agent = h
        .store
        .approve_branch_as_agent(WORKER, same_agent_approver, branch, None, eval.clone())
        .await
        .expect_err("self-approval by agent_id");
    assert!(
        matches!(err_same_agent, StoreError::ApprovalProofRejected(ref r) if r.contains("self-approval")),
        "{err_same_agent:?}"
    );

    // 2. Different agent_id sharing the exact same token.id as the branch is rejected.
    let bound_same_token = h
        .worker_token
        .attenuate(Caveat::BoundSubject(SUPERVISOR.to_string()))
        .expect("bind subject");
    let err_same_token = h
        .store
        .approve_branch_as_agent(SUPERVISOR, bound_same_token, branch, None, eval.clone())
        .await
        .expect_err("self-approval by token id");
    assert!(
        matches!(err_same_token, StoreError::ApprovalProofRejected(ref r) if r.contains("self-approval")),
        "{err_same_token:?}"
    );

    // 3. Another agent holding a wildcard "*" worker token is rejected with ActionNotPermitted.
    let other_wildcard = h.auth.approve_manifest(&CapabilityManifest {
        task_name: "other-worker".to_string(),
        justification: "wildcard".to_string(),
        requested_subject: SUPERVISOR.to_string(),
        requested_actions: ["*"].into_iter().map(String::from).collect(),
        resource_prefix: "/workspace".to_string(),
        max_side_effect: SideEffectLevel::Reversible,
        ttl_ms: 60_000,
        max_effect_budget: 5,
    });
    let err_wildcard = h
        .store
        .approve_branch_as_agent(SUPERVISOR, other_wildcard, branch, None, eval)
        .await
        .expect_err("wildcard token cannot approve");
    assert!(
        matches!(
            err_wildcard,
            StoreError::CapabilityDenied(CapabilityError::ActionNotPermitted { .. })
        ),
        "{err_wildcard:?}"
    );

    h.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime and P-256 arithmetic")]
async fn capability_caveats_enforce_domain_risk_resource_expiry_subject_and_signature() {
    let policy = RiskPolicy {
        sensitive_resource_prefixes: vec!["/workspace/lock".to_string()],
        sensitive_resource_penalty: 30,
        escalate_threshold: 70,
        ..RiskPolicy::default()
    };
    let h = Harness::boot(policy, &[], 10);

    // Multi-action branch: first action under /workspace/tasks, second under /workspace/release_note.
    let multi_branch = h
        .stage_action(
            None,
            WorkspaceAction::AddTask {
                id: "T-m".to_string(),
                title: "m".to_string(),
                priority: 1,
            },
        )
        .await;
    h.stage_action(
        Some(multi_branch),
        WorkspaceAction::SetReleaseNote {
            note: "note".to_string(),
        },
    )
    .await;
    let eval_multi = h.eval_for(multi_branch, PolicyVerdict::Approve);

    // 1. Out-of-scope second action in multi-action branch
    let tasks_only_sup = h
        .supervisor_token
        .attenuate(Caveat::ResourcePrefix("/workspace/tasks".to_string()))
        .expect("narrow prefix");
    let err_res = h
        .store
        .approve_branch_as_agent(
            SUPERVISOR,
            tasks_only_sup,
            multi_branch,
            None,
            eval_multi.clone(),
        )
        .await
        .expect_err("second action outside prefix");
    assert!(matches!(
        err_res,
        StoreError::CapabilityDenied(CapabilityError::ResourceOutOfScope { .. })
    ));

    // 2. Domain mismatch
    let vfs_only_sup = h
        .supervisor_token
        .attenuate(Caveat::AllowedDomains(BTreeSet::from(["vfs".to_string()])))
        .expect("vfs only");
    let err_dom = h
        .store
        .approve_branch_as_agent(
            SUPERVISOR,
            vfs_only_sup,
            multi_branch,
            None,
            eval_multi.clone(),
        )
        .await
        .expect_err("wrong domain");
    assert!(matches!(
        err_dom,
        StoreError::CapabilityDenied(CapabilityError::DomainNotPermitted { .. })
    ));

    // 3. Wrong subject
    let err_subj = h
        .store
        .approve_branch_as_agent(
            "wrong-supervisor",
            h.supervisor_token.clone(),
            multi_branch,
            None,
            eval_multi.clone(),
        )
        .await
        .expect_err("subject mismatch");
    assert!(matches!(
        err_subj,
        StoreError::CapabilityDenied(CapabilityError::SubjectMismatch { .. })
    ));

    // 4. Tampered signature
    let mut tampered = h.supervisor_token.clone();
    tampered.signature = "00".repeat(32);
    let err_sig = h
        .store
        .approve_branch_as_agent(SUPERVISOR, tampered, multi_branch, None, eval_multi.clone())
        .await
        .expect_err("tampered token");
    assert!(matches!(
        err_sig,
        StoreError::CapabilityDenied(CapabilityError::InvalidSignature)
    ));

    // 5. MaxRiskScore exceeded on non-escalated sensitive-path branch
    // SetWorkspaceLock has base 30 + sensitive penalty 30 = 60 (< escalate_threshold 70 -> Active),
    // which must still be rejected by MaxRiskScore(50).
    let sensitive_branch = h
        .stage_action(None, WorkspaceAction::SetWorkspaceLock { locked: true })
        .await;
    assert_eq!(
        h.store
            .snapshot()
            .shadow_branches
            .get(&sensitive_branch)
            .expect("branch")
            .status,
        BranchStatus::Active
    );
    let eval_sens = h.eval_for(sensitive_branch, PolicyVerdict::Approve);
    let low_risk_sup = h
        .supervisor_token
        .attenuate(Caveat::MaxRiskScore(50))
        .expect("max risk 50");
    let err_risk = h
        .store
        .approve_branch_as_agent(SUPERVISOR, low_risk_sup, sensitive_branch, None, eval_sens)
        .await
        .expect_err("risk exceeds MaxRiskScore(50)");
    assert!(matches!(
        err_risk,
        StoreError::CapabilityDenied(CapabilityError::RiskScoreExceeded { score: 60, max: 50 })
    ));

    // 6. Expired token
    let short_sup = h
        .supervisor_token
        .attenuate(Caveat::ExpiresAtMs(1_700_000_005_000))
        .expect("short ttl");
    h.clock.advance(10_000);
    let err_exp = h
        .store
        .approve_branch_as_agent(SUPERVISOR, short_sup, multi_branch, None, eval_multi)
        .await
        .expect_err("expired token");
    assert!(matches!(
        err_exp,
        StoreError::CapabilityDenied(CapabilityError::Expired { .. })
    ));

    h.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime and P-256 arithmetic")]
async fn policy_verdict_replay_staleness_and_human_attestation_guards() {
    let h = Harness::boot(RiskPolicy::default(), &[], 10);

    let b1 = h
        .stage_action(
            None,
            WorkspaceAction::AddTask {
                id: "T-a".to_string(),
                title: "first".to_string(),
                priority: 1,
            },
        )
        .await;
    let b2 = h
        .stage_action(
            None,
            WorkspaceAction::AddTask {
                id: "T-b".to_string(),
                title: "second".to_string(),
                priority: 1,
            },
        )
        .await;

    // 1. Non-Approve verdicts rejected
    for verdict in [PolicyVerdict::Reject, PolicyVerdict::Escalate] {
        let eval = h.eval_for(b1, verdict);
        let err = h
            .store
            .approve_branch_as_agent(SUPERVISOR, h.supervisor_token.clone(), b1, None, eval)
            .await
            .expect_err("non-approve verdict");
        assert!(
            matches!(err, StoreError::ApprovalProofRejected(_)),
            "{err:?}"
        );
    }

    // 2. Replay of b1's evaluation onto b2 rejected
    let eval_b1 = h.eval_for(b1, PolicyVerdict::Approve);
    let err_replay = h
        .store
        .approve_branch_as_agent(
            SUPERVISOR,
            h.supervisor_token.clone(),
            b2,
            None,
            eval_b1.clone(),
        )
        .await
        .expect_err("replay on another branch");
    assert!(matches!(err_replay, StoreError::ApprovalProofRejected(_)));

    // 3. Stale evaluation after worker mutates active branch b1
    h.stage_action(
        Some(b1),
        WorkspaceAction::ToggleTask {
            id: "T-a".to_string(),
            completed: true,
        },
    )
    .await;
    let err_mutated = h
        .store
        .approve_branch_as_agent(SUPERVISOR, h.supervisor_token.clone(), b1, None, eval_b1)
        .await
        .expect_err("stale after worker edit");
    assert!(matches!(err_mutated, StoreError::ApprovalProofRejected(_)));

    // 4. Stale evaluation after concurrent human edit + auto-rebase on b2
    let eval_b2_before = h.eval_for(b2, PolicyVerdict::Approve);
    h.store
        .dispatch_human(
            ALICE,
            WorkspaceAction::SetReleaseNote {
                note: "concurrent human edit".to_string(),
            },
        )
        .await
        .expect("human edit");
    let err_rebased = h
        .store
        .approve_branch_as_agent(
            SUPERVISOR,
            h.supervisor_token.clone(),
            b2,
            None,
            eval_b2_before,
        )
        .await
        .expect_err("stale after rebase");
    assert!(matches!(err_rebased, StoreError::ApprovalProofRejected(_)));

    // Fresh evaluation after rebase succeeds
    let eval_b2_after = h.eval_for(b2, PolicyVerdict::Approve);
    h.store
        .approve_branch_as_agent(
            SUPERVISOR,
            h.supervisor_token.clone(),
            b2,
            None,
            eval_b2_after,
        )
        .await
        .expect("fresh evaluation commits");
    assert!(h.store.snapshot().main_state.tasks.contains_key("T-b"));

    // 5. Reversible branch rejects smuggled unverified Some(attestation)
    let signer = SoftwareSigner::generate().expect("signer");
    let forged_att = signer
        .sign(&penumbra_capability::attestation::ApprovalChallenge {
            branch_id: b1.0,
            effect_id: uuid::Uuid::nil(),
            base_revision: 0,
            approver_user_id: ALICE.to_string(),
            nonce: uuid::Uuid::nil(),
            summary: String::new(),
            payload_digest: [0; 32],
        })
        .expect("sign");
    let err_smuggled = h
        .store
        .approve_branch_with_proof(
            b1,
            None,
            ApprovalProof::Human {
                user_id: ALICE.to_string(),
                attestation: Some(forged_att),
            },
        )
        .await
        .expect_err("unverified attestation on reversible branch");
    assert!(matches!(err_smuggled, StoreError::AttestationRejected(_)));

    h.shutdown().await;
}

fn add_task(id: &str) -> WorkspaceAction {
    WorkspaceAction::AddTask {
        id: id.to_string(),
        title: id.to_string(),
        priority: 1,
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn only_the_creating_token_may_write_into_a_branch() {
    let h = Harness::boot(RiskPolicy::default(), &[], 10);
    let branch = h.stage_action(None, add_task("T-owner")).await;
    let other = h.auth.approve_manifest(&CapabilityManifest {
        task_name: "second worker".to_string(),
        justification: "write elsewhere".to_string(),
        requested_subject: SUPERVISOR.to_string(),
        requested_actions: ["*"].into_iter().map(String::from).collect(),
        resource_prefix: "/workspace".to_string(),
        max_side_effect: SideEffectLevel::Reversible,
        ttl_ms: 60_000,
        max_effect_budget: 10,
    });

    // Another token cannot add to the branch, so its holder cannot slip a change into it and
    // then approve it.
    let err = h
        .store
        .dispatch_agent(
            SUPERVISOR,
            other.clone(),
            Some(branch),
            add_task("T-intruder"),
        )
        .await
        .expect_err("another token");
    assert!(
        matches!(err, StoreError::NotBranchOwner(b) if b == branch),
        "{err:?}"
    );
    let snap = h.store.snapshot();
    assert_eq!(snap.shadow_branches[&branch].action_log.len(), 1);

    // It can still open a branch of its own.
    h.store
        .dispatch_agent(SUPERVISOR, other, None, add_task("T-own"))
        .await
        .expect("own branch");
    h.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn a_delegate_that_wrote_into_a_branch_cannot_approve_it() {
    let h = Harness::boot(RiskPolicy::default(), &[], 10);
    let branch = h.stage_action(None, add_task("T-parent")).await;
    let delegated = h
        .worker_token
        .attenuate(Caveat::BoundSubject(SUPERVISOR.to_string()))
        .expect("bind subject");
    h.store
        .dispatch_agent(SUPERVISOR, delegated, Some(branch), add_task("T-delegate"))
        .await
        .expect("a token attenuated from the creator's may write");
    let contributors = h.store.snapshot().shadow_branches[&branch]
        .contributors
        .clone();
    assert_eq!(
        contributors,
        BTreeSet::from([SUPERVISOR.to_string(), WORKER.to_string()])
    );

    // The delegate holds a separate approver token, but it wrote into this branch.
    let eval = h.eval_for(branch, PolicyVerdict::Approve);
    let err = h
        .store
        .approve_branch_as_agent(SUPERVISOR, h.supervisor_token.clone(), branch, None, eval)
        .await
        .expect_err("self-approval by a contributor");
    assert!(
        matches!(err, StoreError::ApprovalProofRejected(ref r) if r.contains("self-approval")),
        "{err:?}"
    );
    let err = h
        .store
        .approve_branch(SUPERVISOR, branch, None)
        .await
        .expect_err("nor under a human label");
    assert!(
        matches!(err, StoreError::ApprovalProofRejected(ref r) if r.contains("self-approval")),
        "{err:?}"
    );

    // Someone who wrote nothing can.
    h.store
        .approve_branch(ALICE, branch, None)
        .await
        .expect("an uninvolved approver");
    assert!(
        h.store
            .snapshot()
            .main_state
            .tasks
            .contains_key("T-delegate")
    );
    h.shutdown().await;
}
