//! `penumbra_core::saga` の純粋モデル・回復計画テスト（ADR-0076・Miri 検査対象）。

use penumbra_capability::env::SeededEntropy;
use penumbra_core::core_types::Revision;
use penumbra_core::runtime_model::BranchId;
use penumbra_core::saga::{
    SagaError, SagaId, SagaStepSpec, SagaStepState, plan_failure_recovery, validate_step_specs,
};
use serde_json::json;
use uuid::Uuid;

fn step(domain: &str) -> SagaStepSpec {
    SagaStepSpec {
        domain: domain.to_string(),
        forward_tool: format!("{domain}.do"),
        forward_args: json!({}),
        compensation_tool: format!("{domain}.undo"),
        compensation_args: json!({}),
        pin_base_revision: false,
    }
}

#[test]
fn validate_step_specs_rejects_empty_and_duplicate_domains() {
    assert_eq!(validate_step_specs(&[]), Err(SagaError::EmptySteps));

    let dup = vec![step("alpha"), step("beta"), step("alpha")];
    assert_eq!(
        validate_step_specs(&dup),
        Err(SagaError::DuplicateDomain {
            domain: "alpha".to_string()
        })
    );

    let ok = vec![step("alpha"), step("beta"), step("gamma")];
    assert_eq!(validate_step_specs(&ok), Ok(()));
}

#[test]
fn plan_failure_recovery_handles_phase1_phase2_and_post_commit_effect_failures() {
    let b0 = BranchId(Uuid::from_u128(1));
    let b2 = BranchId(Uuid::from_u128(3));
    let b3 = BranchId(Uuid::from_u128(4));

    // 1. Phase 1 ステージング途中（Step 1）で失敗 -> Step 0 の ShadowBranch 破棄のみ、補償なし
    let phase1 = vec![
        SagaStepState::Staged {
            branch_id: b0,
            base_revision: Revision(0),
            awaiting_approval: false,
        },
        SagaStepState::Failed {
            reason: "guard".to_string(),
        },
        SagaStepState::Pending,
    ];
    let plan1 = plan_failure_recovery(&phase1, 1, false);
    assert_eq!(plan1.reject_branches, vec![(0, b0)]);
    assert_eq!(plan1.compensate_steps_reverse, Vec::<usize>::new());

    // 2. Phase 2 で Step 0, 1 が Committed、Step 2 が Main コミット前に拒否、Step 3 が Staged
    //    -> Step 3 は Shadow 破棄、補償は厳密に [1, 0] の逆順
    let phase2_pre = vec![
        SagaStepState::Committed {
            revision: Revision(1),
            effect_id: None,
        },
        SagaStepState::Committed {
            revision: Revision(4),
            effect_id: None,
        },
        SagaStepState::Failed {
            reason: "revision mismatch".to_string(),
        },
        SagaStepState::Staged {
            branch_id: b3,
            base_revision: Revision(0),
            awaiting_approval: true,
        },
    ];
    let plan2 = plan_failure_recovery(&phase2_pre, 2, false);
    assert_eq!(plan2.reject_branches, vec![(3, b3)]);
    assert_eq!(plan2.compensate_steps_reverse, vec![1, 0]);

    // 3. Phase 2 で Step 1 の Main コミット後に非同期 Effect が失敗（failed_after_main_commit = true）
    //    -> 未コミット Step 2 は Shadow 破棄、Step 1 自身も含めて [1, 0] の逆順で補償
    let phase2_effect_fail = vec![
        SagaStepState::Committed {
            revision: Revision(2),
            effect_id: None,
        },
        SagaStepState::Staged {
            branch_id: BranchId(Uuid::from_u128(2)),
            base_revision: Revision(0),
            awaiting_approval: true,
        },
        SagaStepState::Staged {
            branch_id: b2,
            base_revision: Revision(0),
            awaiting_approval: false,
        },
    ];
    let plan3 = plan_failure_recovery(&phase2_effect_fail, 1, true);
    assert_eq!(plan3.reject_branches, vec![(2, b2)]);
    assert_eq!(plan3.compensate_steps_reverse, vec![1, 0]);
}

#[test]
fn saga_id_generation_is_deterministic_from_seeded_entropy() {
    let e1 = SeededEntropy::new(12345);
    let e2 = SeededEntropy::new(12345);
    let id1 = SagaId::generate(&e1);
    let id2 = SagaId::generate(&e2);
    assert_eq!(id1, id2);
    let id3 = SagaId::generate(&e1);
    assert_ne!(id1, id3);
}
