//! Pure-core tests for typed approval proofs, evaluation digest, and provenance (Miri-checked).

use penumbra_capability::env::Environment;
use penumbra_capability::{
    ACTION_APPROVE_BRANCH, CapabilityAuthority, SideEffectLevel,
    attestation::{ApprovalAttestation, DeviceId},
};
use penumbra_core::approval::{
    ApprovalProof, ApprovalRecord, ApproverKind, MAX_POLICY_RATIONALE_BYTES,
    PolicyEvaluationRecord, PolicyVerdict,
};
use penumbra_core::core_types::{
    ActionMeta, DiffEntry, DiffKind, McpToolSpec, Revision, StateDiff, StateDomain,
    TransitionOutput, ViewNodeIr,
};
use penumbra_core::history::Provenance;
use penumbra_core::risk::{RiskAssessment, RiskDecision, RiskFactor};
use penumbra_core::runtime_model::{BranchId, BranchStatus, ShadowBranch};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
enum DummyAction {
    Edit(String),
}

#[derive(Debug, Clone)]
struct DummyDomain;

impl StateDomain for DummyDomain {
    type State = String;
    type Computed = usize;
    type Action = DummyAction;
    type Effect = String;
    type EffectResult = String;

    fn domain_name() -> &'static str {
        "dummy"
    }

    fn initial_state() -> Self::State {
        String::new()
    }

    fn compute(state: &Self::State) -> Self::Computed {
        state.len()
    }

    fn action_meta(action: &Self::Action) -> ActionMeta {
        match action {
            DummyAction::Edit(s) => ActionMeta {
                name: "dummy.edit".to_string(),
                resource: "/dummy/text".to_string(),
                side_effect: SideEffectLevel::Reversible,
                cost: 1,
                risk_score: 10,
                summary: format!("edit ({} bytes)", s.len()),
                external_destination: None,
                monetary_amount: None,
            },
        }
    }

    fn check_guard(
        _state: &Self::State,
        _computed: &Self::Computed,
        _action: &Self::Action,
    ) -> Result<(), String> {
        Ok(())
    }

    fn transition(state: &Self::State, action: &Self::Action) -> TransitionOutput<Self> {
        match action {
            DummyAction::Edit(s) => TransitionOutput {
                new_state: if state.is_empty() {
                    s.clone()
                } else {
                    format!("{state}\n{s}")
                },
                pending_effect: None,
                read_result: None,
            },
        }
    }

    fn apply_effect_result(state: &Self::State, _result: Self::EffectResult) -> Self::State {
        state.clone()
    }

    fn diff_states(base: &Self::State, draft: &Self::State) -> StateDiff {
        if base == draft {
            StateDiff::default()
        } else {
            StateDiff {
                entries: vec![DiffEntry {
                    path: "/dummy/text".to_string(),
                    kind: DiffKind::Modified,
                    before: Some(base.clone()),
                    after: Some(draft.clone()),
                }],
            }
        }
    }

    fn project_mcp_tools(_state: &Self::State, _computed: &Self::Computed) -> Vec<McpToolSpec> {
        Vec::new()
    }

    fn project_view(
        _main: &Self::State,
        _main_computed: &Self::Computed,
        _shadow: Option<(&Self::State, &Self::Computed)>,
        _awaiting_approval: bool,
    ) -> ViewNodeIr {
        ViewNodeIr {
            id: "root".to_string(),
            kind: "Root".to_string(),
            label: "Dummy".to_string(),
            enabled: true,
            layer_tag: 0,
            diff_badge: None,
            children: Vec::new(),
        }
    }

    fn parse_mcp_call(_tool_name: &str, _args: serde_json::Value) -> Result<Self::Action, String> {
        Err("unsupported".to_string())
    }
}

fn sample_branch(base_revision: u64, branch_id: BranchId) -> ShadowBranch<DummyDomain> {
    let base = DummyDomain::initial_state();
    let act = DummyAction::Edit("hello".to_string());
    let draft = DummyDomain::transition(&base, &act).new_state;
    let draft_computed = DummyDomain::compute(&draft);
    let diff = DummyDomain::diff_states(&base, &draft);
    ShadowBranch {
        branch_id,
        agent_id: "worker-1".to_string(),
        contributors: std::collections::BTreeSet::new(),
        base_revision: Revision(base_revision),
        draft_state: draft,
        draft_computed,
        action_log: vec![act],
        pending_effect: None,
        escalation: None,
        provenance: Provenance::default(),
        diff,
        status: BranchStatus::Active,
    }
}

#[test]
fn policy_evaluation_record_validation_checks_bounds() {
    let valid = PolicyEvaluationRecord {
        policy_id: "supervisor-default".to_string(),
        policy_version: "1.0.0".to_string(),
        inputs_digest: [0x11; 32],
        verdict: PolicyVerdict::Approve,
        rationale: "low risk reversible task".to_string(),
    };
    assert!(valid.validate().is_ok());

    let mut empty_id = valid.clone();
    empty_id.policy_id = "   ".to_string();
    assert!(empty_id.validate().is_err());

    let mut empty_ver = valid.clone();
    empty_ver.policy_version = String::new();
    assert!(empty_ver.validate().is_err());

    let mut empty_rationale = valid.clone();
    empty_rationale.rationale = "\n\t ".to_string();
    assert!(empty_rationale.validate().is_err());

    let mut too_long = valid;
    too_long.rationale = "a".repeat(MAX_POLICY_RATIONALE_BYTES + 1);
    assert!(too_long.validate().is_err());
}

#[test]
fn shadow_branch_evaluation_digest_is_deterministic_and_sensitive() {
    let id1 = BranchId(Uuid::from_u128(1));
    let id2 = BranchId(Uuid::from_u128(2));

    let b1 = sample_branch(10, id1);
    let b1_copy = sample_branch(10, id1);
    assert_eq!(
        b1.evaluation_digest().expect("digest"),
        b1_copy.evaluation_digest().expect("digest")
    );

    let b_diff_id = sample_branch(10, id2);
    assert_ne!(
        b1.evaluation_digest().expect("digest"),
        b_diff_id.evaluation_digest().expect("digest")
    );

    let b_diff_rev = sample_branch(11, id1);
    assert_ne!(
        b1.evaluation_digest().expect("digest"),
        b_diff_rev.evaluation_digest().expect("digest")
    );

    let mut b_diff_action = sample_branch(10, id1);
    b_diff_action
        .action_log
        .push(DummyAction::Edit("more".to_string()));
    assert_ne!(
        b1.evaluation_digest().expect("digest"),
        b_diff_action.evaluation_digest().expect("digest")
    );

    let mut b_diff_diff = sample_branch(10, id1);
    b_diff_diff.diff = StateDiff::default();
    assert_ne!(
        b1.evaluation_digest().expect("digest"),
        b_diff_diff.evaluation_digest().expect("digest")
    );

    let mut b_escalated = sample_branch(10, id1);
    b_escalated.escalation = Some(RiskAssessment {
        effective_score: 75,
        decision: RiskDecision::RequireApproval,
        factors: vec![RiskFactor::BaseActionRisk { score: 75 }],
        summary: "escalated".to_string(),
    });
    assert_ne!(
        b1.evaluation_digest().expect("digest"),
        b_escalated.evaluation_digest().expect("digest")
    );
}

#[test]
fn approval_proof_debug_redacts_token_signature_and_records_provenance() {
    let (env, _) = Environment::deterministic(1, 1_700_000_000_000);
    let auth = CapabilityAuthority::new("kernel", [0x33; 32], env);
    let token = auth.mint(
        "supervisor",
        BTreeSet::from([ACTION_APPROVE_BRANCH.to_string()]),
        "/dummy",
        SideEffectLevel::Reversible,
        u64::MAX,
        5,
    );

    let eval = PolicyEvaluationRecord {
        policy_id: "default".to_string(),
        policy_version: "1".to_string(),
        inputs_digest: [0x22; 32],
        verdict: PolicyVerdict::Approve,
        rationale: "ok".to_string(),
    };
    let proof = ApprovalProof::Agent {
        agent_id: "supervisor".to_string(),
        token: Box::new(token.clone()),
        policy_evaluation: eval.clone(),
    };
    let debug = format!("{proof:?}");
    assert!(!debug.contains(&token.signature), "secret signature leaked");
    assert!(debug.contains("<redacted>"));
    assert_eq!(proof.approver_kind(), ApproverKind::Agent);
    assert_eq!(proof.approver_id(), "supervisor");
    assert_eq!(proof.commit_approver_label(), "agent:supervisor");

    let agent_rec = ApprovalRecord::from_agent("supervisor".to_string(), &token, eval, true);
    assert_eq!(agent_rec.approver_kind, ApproverKind::Agent);
    assert_eq!(agent_rec.approver_token_id, Some(token.id));
    assert_eq!(agent_rec.approver_scope_digest, Some(token.scope_digest()));
    assert!(agent_rec.escalated);

    let mut prov = Provenance::default();
    prov.record_approval(agent_rec, proof.commit_approver_label());
    assert_eq!(prov.approver.as_deref(), Some("agent:supervisor"));
    assert_eq!(prov.approvals.len(), 1);
    assert_eq!(prov.approval_signature_digest, None);

    // Human attestation record captures device id and signature digest without raw signature.
    let att = ApprovalAttestation {
        device_id: DeviceId([0xAA; 16]),
        signature: vec![0xBB; 64],
    };
    let human_rec = ApprovalRecord::from_human("alice".to_string(), Some(&att), false);
    assert_eq!(human_rec.approver_kind, ApproverKind::Human);
    assert_eq!(human_rec.device_id, Some(att.device_id.to_string()));
    assert!(human_rec.signature_digest.is_some());
    let mut human_prov = Provenance::default();
    human_prov.record_approval(human_rec.clone(), "alice".to_string());
    assert_eq!(human_prov.approver.as_deref(), Some("alice"));
    assert_eq!(
        human_prov.approval_signature_digest,
        human_rec.signature_digest
    );
}
