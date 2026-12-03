//! Capability 層の Miri 検証（HMAC チェーンと単調縮小委譲）。

use penumbra_capability::env::Environment;
use penumbra_capability::{
    ACTION_APPROVE_BRANCH, ACTION_REJECT_BRANCH, CapabilityAuthority, CapabilityCheckRequest,
    CapabilityError, CapabilityManifest, Caveat, SideEffectLevel, is_approval_action,
};
use std::collections::BTreeSet;

#[test]
fn miri_capability_hmac_chain_and_monotonic_attenuation() {
    let auth = CapabilityAuthority::new(
        "miri-kernel",
        [0x5Au8; 32],
        Environment::deterministic(1, 1_700_000_000_000).0,
    );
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
fn miri_approval_actions_and_approver_caveats() {
    assert!(is_approval_action(ACTION_APPROVE_BRANCH));
    assert!(is_approval_action(ACTION_REJECT_BRANCH));
    assert!(!is_approval_action("workspace.add_task"));

    let auth = CapabilityAuthority::new(
        "miri-kernel",
        [0x7Cu8; 32],
        Environment::deterministic(2, 1_700_000_000_000).0,
    );

    // 1. ワイルドカード "*" トークンは approve_branch / reject_branch を許可せず、
    //    attenuate でも特権アクションを追加できない
    let worker = auth.mint(
        "worker",
        BTreeSet::from(["*".to_string()]),
        "/",
        SideEffectLevel::Irreversible,
        u64::MAX,
        10,
    );
    assert!(!worker.permits_tool(ACTION_APPROVE_BRANCH, SideEffectLevel::Reversible, 1_000));
    assert!(!worker.permits_tool(ACTION_REJECT_BRANCH, SideEffectLevel::Reversible, 1_000));
    assert!(worker.permits_tool("workspace.add_task", SideEffectLevel::Reversible, 1_000));

    let approve_req = CapabilityCheckRequest {
        caller_subject: "worker",
        action: ACTION_APPROVE_BRANCH,
        resource: "/workspace/tasks/T-1",
        side_effect: SideEffectLevel::Reversible,
        cost: 1,
        used_budget: 0,
        now_ms: 1_000,
    };
    assert!(matches!(
        auth.verify(&worker, &approve_req),
        Err(CapabilityError::ActionNotPermitted { .. })
    ));
    assert!(matches!(
        worker.attenuate(Caveat::AllowedActions(BTreeSet::from([
            ACTION_APPROVE_BRANCH.to_string()
        ]))),
        Err(CapabilityError::InvalidAttenuation(_))
    ));
    assert!(matches!(
        worker.attenuate(Caveat::AllowedActions(BTreeSet::from([
            ACTION_REJECT_BRANCH.to_string()
        ]))),
        Err(CapabilityError::InvalidAttenuation(_))
    ));

    // 2. 明示的承認トークンは検証・縮小委譲でき、"*" を再導入できない
    let supervisor = auth.mint(
        "supervisor",
        BTreeSet::from([
            ACTION_APPROVE_BRANCH.to_string(),
            ACTION_REJECT_BRANCH.to_string(),
        ]),
        "/workspace",
        SideEffectLevel::Reversible,
        u64::MAX,
        5,
    );
    assert!(supervisor.permits_tool(ACTION_APPROVE_BRANCH, SideEffectLevel::Reversible, 1_000));
    assert!(matches!(
        supervisor.attenuate(Caveat::AllowedActions(BTreeSet::from(["*".to_string()]))),
        Err(CapabilityError::InvalidAttenuation(_))
    ));

    let narrowed = supervisor
        .attenuate(Caveat::AllowedActions(BTreeSet::from([
            ACTION_APPROVE_BRANCH.to_string(),
        ])))
        .expect("narrow to approve_branch")
        .attenuate(Caveat::MaxRiskScore(60))
        .expect("narrow max risk score")
        .attenuate(Caveat::AllowedDomains(BTreeSet::from([
            "workspace".to_string(),
            "vfs".to_string(),
        ])))
        .expect("narrow allowed domains")
        .attenuate(Caveat::MaxRiskScore(40))
        .expect("further narrow max risk score")
        .attenuate(Caveat::AllowedDomains(BTreeSet::from([
            "workspace".to_string()
        ])))
        .expect("further narrow allowed domains");

    let sup_req = CapabilityCheckRequest {
        caller_subject: "supervisor",
        ..approve_req
    };
    let grant = auth.verify(&narrowed, &sup_req).expect("verified");
    assert_eq!(grant.max_risk_score, 40);
    assert_eq!(
        grant.allowed_domains,
        Some(BTreeSet::from(["workspace".to_string()]))
    );
    assert!(!narrowed.permits_tool(ACTION_REJECT_BRANCH, SideEffectLevel::Reversible, 1_000));

    // 権限拡大方向の attenuation は拒否
    assert!(matches!(
        narrowed.attenuate(Caveat::MaxRiskScore(50)),
        Err(CapabilityError::InvalidAttenuation(_))
    ));
    assert!(matches!(
        narrowed.attenuate(Caveat::AllowedDomains(BTreeSet::new())),
        Err(CapabilityError::InvalidAttenuation(_))
    ));
    assert!(matches!(
        narrowed.attenuate(Caveat::AllowedDomains(BTreeSet::from([
            "workspace".to_string(),
            "vfs".to_string()
        ]))),
        Err(CapabilityError::InvalidAttenuation(_))
    ));

    // 3. scope_digest は caveat に依存し、signature を変えても不変
    assert_ne!(supervisor.scope_digest(), narrowed.scope_digest());
    let mut sig_changed = narrowed.clone();
    sig_changed.signature = "ff".repeat(32);
    assert_eq!(narrowed.scope_digest(), sig_changed.scope_digest());

    // 4. マニフェストのリスクスコアは承認アクションで +20 される
    let approval_manifest = CapabilityManifest {
        task_name: "Supervisor".to_string(),
        justification: "Approve reversible edits".to_string(),
        requested_subject: "supervisor".to_string(),
        requested_actions: BTreeSet::from([ACTION_APPROVE_BRANCH.to_string()]),
        resource_prefix: "/workspace".to_string(),
        max_side_effect: SideEffectLevel::Reversible,
        ttl_ms: 60_000,
        max_effect_budget: 5,
    };
    assert_eq!(approval_manifest.risk_score(), 45);
}
