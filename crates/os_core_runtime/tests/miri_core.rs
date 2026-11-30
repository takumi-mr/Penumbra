use os_core_runtime::capability::{
    CapabilityAuthority, CapabilityCheckRequest, CapabilityError, CapabilityManifest, Caveat,
    SideEffectLevel,
};
use os_core_runtime::core_types::{DiffKind, HlcTimestamp, Revision, StateDomain};
use os_core_runtime::demo_domain::{WorkspaceAction, WorkspaceDomain};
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
    assert!(base.release_note.is_empty());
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
