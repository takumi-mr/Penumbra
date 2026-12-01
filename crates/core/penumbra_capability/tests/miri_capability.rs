//! Capability 層の Miri 検証（HMAC チェーンと単調縮小委譲）。

use penumbra_capability::env::Environment;
use penumbra_capability::{
    CapabilityAuthority, CapabilityCheckRequest, CapabilityError, CapabilityManifest, Caveat,
    SideEffectLevel,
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
