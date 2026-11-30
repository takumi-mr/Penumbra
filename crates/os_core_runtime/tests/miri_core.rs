use os_core_runtime::capability::{
    CapabilityAuthority, CapabilityCheckRequest, CapabilityError, CapabilityManifest, Caveat,
    SideEffectLevel,
};
use os_core_runtime::core_types::{DiffKind, HlcTimestamp, Revision, StateDomain};
use os_core_runtime::demo_domain::{WorkspaceAction, WorkspaceDomain};
use os_core_runtime::risk::{RiskDecision, RiskEvalContext, RiskEvaluator, RiskFactor, RiskPolicy};
use serde_json::json;
use std::collections::BTreeSet;

#[test]
fn miri_capability_hmac_chain_and_monotonic_attenuation() {
    let auth = CapabilityAuthority::new("miri-kernel", [0x5Au8; 32]);
    let token = auth.mint(
        "agent-alpha",
        BTreeSet::from([
            "workspace.add_task".to_string(),
            "workspace.publish_release".to_string(),
        ]),
        "/workspace",
        SideEffectLevel::Irreversible,
        u64::MAX,
        10,
    );

    let narrowed = token
        .attenuate(Caveat::MaxSideEffect(SideEffectLevel::Reversible))
        .unwrap()
        .attenuate(Caveat::ResourcePrefix("/workspace/tasks".to_string()))
        .unwrap()
        .attenuate(Caveat::MaxEffectBudget(2))
        .unwrap()
        .attenuate(Caveat::BoundSubject("sub-agent".to_string()))
        .unwrap();

    let req = CapabilityCheckRequest {
        caller_subject: "sub-agent",
        action: "workspace.add_task",
        resource: "/workspace/tasks/T-1",
        side_effect: SideEffectLevel::Reversible,
        cost: 1,
        used_budget: 1,
        now_ms: 1_000,
    };
    assert!(auth.verify(&narrowed, &req).is_ok());

    let mut tampered = narrowed.clone();
    tampered.signature = "00".repeat(32);
    assert!(matches!(
        auth.verify(&tampered, &req),
        Err(CapabilityError::InvalidSignature)
    ));

    let manifest = CapabilityManifest {
        task_name: "Miri Risk Check".to_string(),
        justification: "Verify manifest scoring".to_string(),
        requested_subject: "sub-agent".to_string(),
        requested_actions: BTreeSet::from(["*".to_string()]),
        resource_prefix: "/".to_string(),
        max_side_effect: SideEffectLevel::Irreversible,
        ttl_ms: 1_000,
        max_effect_budget: 25,
    };
    assert_eq!(manifest.risk_score(), 100);
}

#[test]
fn miri_pure_transition_im_structural_sharing_diff_and_dual_projection() {
    let base = WorkspaceDomain::initial_state();
    let base_computed = WorkspaceDomain::compute(&base);
    assert!(!base_computed.can_publish_release);

    // 1. O(1) structural sharing fork + pure transition
    let out1 = WorkspaceDomain::transition(
        &base,
        &WorkspaceAction::AddTask {
            id: "T-2".to_string(),
            title: "Miri UB verification".to_string(),
            priority: 2,
        },
    );
    let out2 = WorkspaceDomain::transition(
        &out1.new_state,
        &WorkspaceAction::SetReleaseNote {
            note: "Verified under Miri".to_string(),
        },
    );
    let draft = out2.new_state;
    let draft_computed = WorkspaceDomain::compute(&draft);

    // Base state must remain completely untouched
    assert!(!base.tasks.contains_key("T-2"));
    assert_eq!(base.release_note, "");
    assert!(draft_computed.can_publish_release);

    // 2. Semantic diff extraction
    let diff = WorkspaceDomain::diff_states(&base, &draft);
    assert_eq!(diff.entries.len(), 2);
    assert!(
        diff.entries
            .iter()
            .any(|e| e.path == "/workspace/tasks/T-2" && e.kind == DiffKind::Added)
    );
    assert!(
        diff.entries
            .iter()
            .any(|e| e.path == "/workspace/release_note" && e.kind == DiffKind::Modified)
    );

    // 3. Dual Projection equivalence (UI enabled == MCP guard_passed)
    let mcp_tools = WorkspaceDomain::project_mcp_tools(&draft, &draft_computed);
    let view =
        WorkspaceDomain::project_view(&base, &base_computed, Some((&draft, &draft_computed)), true);
    let shadow_panel = &view.children[1];
    let secure_chrome = view.children.last().unwrap();
    assert_eq!(secure_chrome.layer_tag, 2);

    let mcp_ok: BTreeSet<String> = mcp_tools
        .into_iter()
        .filter(|t| t.guard_passed)
        .map(|t| t.name)
        .collect();
    let ui_ok: BTreeSet<String> = shadow_panel
        .children
        .iter()
        .filter(|n| n.enabled)
        .map(|n| n.id.trim_start_matches("btn:").to_string())
        .collect();
    assert_eq!(mcp_ok, ui_ok);

    // 4. MCP call parsing & guard verification
    let parsed = WorkspaceDomain::parse_mcp_call(
        "workspace.publish_release",
        json!({ "version": "1.0.0", "target_endpoint": "https://miri.local" }),
    )
    .unwrap();
    assert!(WorkspaceDomain::check_guard(&draft, &draft_computed, &parsed).is_ok());
    assert!(WorkspaceDomain::check_guard(&base, &base_computed, &parsed).is_err());
}

#[test]
fn miri_hlc_monotonicity_and_revision_ordering() {
    let mut local = HlcTimestamp {
        physical_ms: 1_000,
        logical: 0,
        node_id: 1,
    };
    let t1 = local.tick();
    let t2 = local.tick();
    assert!(t2 > t1);

    let remote = HlcTimestamp {
        physical_ms: t2.physical_ms + 500,
        logical: 7,
        node_id: 2,
    };
    let merged = local.merge(remote);
    assert!(merged > remote);
    assert!(merged > t2);

    let r0 = Revision::default();
    let r1 = r0.next();
    assert_eq!(r1, Revision(1));
}

#[test]
fn miri_risk_evaluator_escalation_and_hard_deny() {
    let mut policy = RiskPolicy::default();
    policy
        .trusted_destinations
        .insert("https://trusted.local".to_string());

    // 1. 低リスク Reversible は自動通過 (Allow)
    let low_rev = RiskEvaluator::evaluate(
        &policy,
        &RiskEvalContext {
            action_name: "workspace.add_task",
            resource: "/workspace/tasks/T-1",
            side_effect: SideEffectLevel::Reversible,
            base_risk_score: 15,
            external_destination: None,
            monetary_amount: None,
            used_budget_after: 1,
            max_effect_budget: 20,
            diff_entry_count: 1,
        },
    );
    assert_eq!(low_rev.decision, RiskDecision::Allow);
    assert_eq!(low_rev.effective_score, 15);

    // 2. 未知外部宛先 + 高予算消費率 + 大量差分で Reversible が RequireApproval へ昇格
    let escalated = RiskEvaluator::evaluate(
        &policy,
        &RiskEvalContext {
            action_name: "workspace.sync_external",
            resource: "/workspace/sync",
            side_effect: SideEffectLevel::Reversible,
            base_risk_score: 10,
            external_destination: Some("https://unknown.example/webhook"),
            monetary_amount: None,
            used_budget_after: 16,
            max_effect_budget: 20,
            diff_entry_count: 12,
        },
    );
    assert_eq!(escalated.decision, RiskDecision::RequireApproval);
    assert_eq!(escalated.effective_score, 85); // 10 + 30 + 20 + 25
    assert!(escalated.factors.iter().any(|f| matches!(
        f,
        RiskFactor::UnknownExternalDestination { destination, .. } if destination == "https://unknown.example/webhook"
    )));
    assert!(
        escalated
            .factors
            .iter()
            .any(|f| matches!(f, RiskFactor::HighBudgetUtilization { .. }))
    );
    assert!(
        escalated
            .factors
            .iter()
            .any(|f| matches!(f, RiskFactor::LargeStateDiff { .. }))
    );

    // 3. 信頼済み宛先なら未知宛先ペナルティなし、金額上限超過のみでスコア加算
    let monetary = RiskEvaluator::evaluate(
        &policy,
        &RiskEvalContext {
            action_name: "billing.transfer",
            resource: "/system/billing/payout",
            side_effect: SideEffectLevel::Reversible,
            base_risk_score: 10,
            external_destination: Some("https://trusted.local/payout"),
            monetary_amount: Some(50_000),
            used_budget_after: 1,
            max_effect_budget: 20,
            diff_entry_count: 1,
        },
    );
    assert_eq!(monetary.decision, RiskDecision::RequireApproval);
    assert_eq!(monetary.effective_score, 80); // 10 + 40(monetary) + 30(/system/)
    assert!(
        monetary
            .factors
            .iter()
            .any(|f| matches!(f, RiskFactor::MonetaryLimitExceeded { .. }))
    );
    assert!(
        monetary
            .factors
            .iter()
            .any(|f| matches!(f, RiskFactor::SensitiveResourcePath { .. }))
    );

    // 4. 不変条件 4: Irreversible はスコアが低くても必ず RequireApproval
    let low_irrev = RiskEvaluator::evaluate(
        &policy,
        &RiskEvalContext {
            action_name: "workspace.notify",
            resource: "/workspace/notify",
            side_effect: SideEffectLevel::Irreversible,
            base_risk_score: 10,
            external_destination: Some("https://trusted.local/hook"),
            monetary_amount: None,
            used_budget_after: 1,
            max_effect_budget: 20,
            diff_entry_count: 0,
        },
    );
    assert_eq!(low_irrev.decision, RiskDecision::RequireApproval);

    // 5. hard_deny_threshold による極端な高リスクの即時拒否
    policy.hard_deny_threshold = Some(90);
    let denied = RiskEvaluator::evaluate(
        &policy,
        &RiskEvalContext {
            action_name: "workspace.publish_release",
            resource: "/system/releases/v9",
            side_effect: SideEffectLevel::Irreversible,
            base_risk_score: 85,
            external_destination: Some("https://evil.example"),
            monetary_amount: None,
            used_budget_after: 5,
            max_effect_budget: 20,
            diff_entry_count: 1,
        },
    );
    assert_eq!(denied.decision, RiskDecision::Deny);
    assert_eq!(denied.effective_score, 100);
}
