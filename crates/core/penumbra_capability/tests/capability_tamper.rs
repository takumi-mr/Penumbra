//! Macaroon の縮小委譲と改ざん検知の Miri 対応テスト。

use penumbra_capability::env::Environment;
use penumbra_capability::{
    CapabilityAuthority, CapabilityCheckRequest, CapabilityError, CapabilityManifest, Caveat,
    SideEffectLevel,
};

fn full_workspace_manifest(subject: &str) -> CapabilityManifest {
    CapabilityManifest {
        task_name: "Integration Test".to_string(),
        justification: "Test workspace operations".to_string(),
        requested_subject: subject.to_string(),
        requested_actions: [
            "workspace.inspect_summary",
            "workspace.add_task",
            "workspace.toggle_task",
            "workspace.set_release_note",
            "workspace.set_lock",
            "workspace.publish_release",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        resource_prefix: "/workspace".to_string(),
        max_side_effect: SideEffectLevel::Irreversible,
        ttl_ms: 60_000,
        max_effect_budget: 20,
    }
}

#[test]
fn capability_macaroon_attenuation_and_tamper_detection() {
    let auth = CapabilityAuthority::new_ephemeral(
        "kernel",
        Environment::deterministic(1, 1_700_000_000_000).0,
    );
    let root = auth.approve_manifest(&full_workspace_manifest("parent-agent"));

    // 1. 正常な縮小委譲（副作用レベル・リソース・サブジェクト・予算を狭める）
    let sub = root
        .attenuate(Caveat::MaxSideEffect(SideEffectLevel::Reversible))
        .expect("narrow side effect")
        .attenuate(Caveat::ResourcePrefix("/workspace/tasks".to_string()))
        .expect("narrow resource")
        .attenuate(Caveat::MaxEffectBudget(3))
        .expect("narrow budget")
        .attenuate(Caveat::BoundSubject("child-agent".to_string()))
        .expect("bind subject");

    // 許可範囲内リクエストは通過
    let ok_req = CapabilityCheckRequest {
        caller_subject: "child-agent",
        action: "workspace.add_task",
        resource: "/workspace/tasks/T-9",
        side_effect: SideEffectLevel::Reversible,
        cost: 1,
        used_budget: 0,
        now_ms: auth.environment().now_ms(),
    };
    assert!(auth.verify(&sub, &ok_req).is_ok());

    // 縮小された副作用上限超過は拒否
    let irrev_req = CapabilityCheckRequest {
        side_effect: SideEffectLevel::Irreversible,
        ..ok_req.clone()
    };
    assert!(matches!(
        auth.verify(&sub, &irrev_req),
        Err(CapabilityError::SideEffectExceeded { .. })
    ));

    // リソーススコープ外は拒否
    let out_of_scope_req = CapabilityCheckRequest {
        resource: "/workspace/release_note",
        ..ok_req.clone()
    };
    assert!(matches!(
        auth.verify(&sub, &out_of_scope_req),
        Err(CapabilityError::ResourceOutOfScope { .. })
    ));

    // 予算超過は拒否
    let over_budget_req = CapabilityCheckRequest {
        used_budget: 3,
        cost: 1,
        ..ok_req.clone()
    };
    assert!(matches!(
        auth.verify(&sub, &over_budget_req),
        Err(CapabilityError::BudgetExceeded { .. })
    ));

    // 2. 権限拡張しようとした attenuation は拒否
    assert!(matches!(
        sub.attenuate(Caveat::MaxSideEffect(SideEffectLevel::Irreversible)),
        Err(CapabilityError::InvalidAttenuation(_))
    ));
    assert!(matches!(
        sub.attenuate(Caveat::ResourcePrefix("/workspace".to_string())),
        Err(CapabilityError::InvalidAttenuation(_))
    ));

    // 3. トークン改ざんは HMAC チェーン検証で物理拒否
    let mut forged = sub.clone();
    forged.caveats.pop();
    assert!(matches!(
        auth.verify(&forged, &ok_req),
        Err(CapabilityError::InvalidSignature)
    ));
}
