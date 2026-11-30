use os_core_runtime::approval_console::{
    ConsoleCommand, format_branch_detail, format_branch_list, format_store_event,
    parse_console_command, resolve_branch_id,
};
use os_core_runtime::capability::{
    CapabilityAuthority, CapabilityCheckRequest, CapabilityError, CapabilityManifest, Caveat,
    SideEffectLevel,
};
use os_core_runtime::core_types::{
    DiffKind, HlcTimestamp, Revision, StateDiff, StateDomain, ViewNodeIr,
};
use os_core_runtime::demo_domain::{WorkspaceAction, WorkspaceDomain};
use os_core_runtime::frame_snapshot::{FrameSignature, SnapshotError, SnapshotTolerance};
use os_core_runtime::gpu_compositor::{DirtyFrameTracker, GpuCompositor, RenderedFrame};
use os_core_runtime::layout_engine::{
    ComputedNodeRect, HitTestResult, LayoutError, LayoutRect, RetainedLayoutEngine,
};
use os_core_runtime::mini_app::{MiniAppCommand, MiniAppSessionState, route_pointer_click};
use os_core_runtime::risk::{
    RiskAssessment, RiskDecision, RiskEvalContext, RiskEvaluator, RiskFactor, RiskPolicy,
};
use os_core_runtime::runtime_model::{BranchId, BranchStatus, ShadowBranch, Snapshot, StoreEvent};
use os_core_runtime::scene_ir::{
    LAYER_SECURE_CHROME, QUAD_FLAG_HATCH_PATTERN, QUAD_FLAG_SECURE_FRAME, QUAD_INSTANCE_BYTE_SIZE,
    SceneError, SceneIrBuilder,
};
use serde_json::json;
use std::collections::BTreeSet;
use uuid::Uuid;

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
        .map(|n| {
            n.id.trim_start_matches("shadow:")
                .trim_start_matches("btn:")
                .to_string()
        })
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

#[test]
fn miri_console_command_parsing_branch_resolution_and_formatting() {
    // 1. コマンドパースとエラー系
    assert_eq!(parse_console_command("help").unwrap(), ConsoleCommand::Help);
    assert_eq!(parse_console_command("?").unwrap(), ConsoleCommand::Help);
    assert_eq!(
        parse_console_command("status").unwrap(),
        ConsoleCommand::Status
    );
    assert_eq!(parse_console_command("ls").unwrap(), ConsoleCommand::List);
    assert_eq!(
        parse_console_command("inspect abcd").unwrap(),
        ConsoleCommand::Inspect {
            branch_prefix: Some("abcd".to_string())
        }
    );
    assert_eq!(
        parse_console_command("a").unwrap(),
        ConsoleCommand::Approve {
            branch_prefix: None
        }
    );
    assert_eq!(
        parse_console_command("reject 1234").unwrap(),
        ConsoleCommand::Reject {
            branch_prefix: Some("1234".to_string())
        }
    );
    let uid = Uuid::from_u128(0x1111_2222_3333_4444_5555_6666_7777_8888);
    assert_eq!(
        parse_console_command(&format!("cancel {uid}")).unwrap(),
        ConsoleCommand::CancelEffect {
            effect_id: os_core_runtime::EffectId(uid)
        }
    );
    assert_eq!(parse_console_command("q").unwrap(), ConsoleCommand::Quit);

    assert!(parse_console_command("   ").is_err());
    assert!(parse_console_command("bogus").is_err());
    assert!(parse_console_command("cancel not-a-uuid").is_err());

    // 2. BranchId 解決ロジック
    let b1 = BranchId(Uuid::from_u128(0xaaaa_0000_0000_0000_0000_0000_0000_0001));
    let b2 = BranchId(Uuid::from_u128(0xbbbb_0000_0000_0000_0000_0000_0000_0002));
    let b3 = BranchId(Uuid::from_u128(0xaaaa_1111_0000_0000_0000_0000_0000_0003));

    assert_eq!(resolve_branch_id(&[b1, b2], &[b2], None).unwrap(), b2);
    assert_eq!(resolve_branch_id(&[b1], &[], None).unwrap(), b1);
    assert!(resolve_branch_id(&[], &[], None).is_err());
    assert!(resolve_branch_id(&[b1, b2], &[], None).is_err());
    assert!(resolve_branch_id(&[b1, b3], &[], Some("aaaa_1111")).is_err()); // hyphenated UUID string
    assert_eq!(
        resolve_branch_id(&[b1, b3], &[], Some("aaaa1")).unwrap(),
        b3
    );
    assert!(resolve_branch_id(&[b1, b3], &[], Some("aaaa")).is_err());
    assert!(resolve_branch_id(&[b1, b3], &[], Some("cccc")).is_err());

    // 3. フォーマット関数（Miri 下で UB なし）
    let base = WorkspaceDomain::initial_state();
    let base_comp = WorkspaceDomain::compute(&base);
    let draft = WorkspaceDomain::transition(
        &base,
        &WorkspaceAction::SetReleaseNote {
            note: "Miri console note".to_string(),
        },
    )
    .new_state;
    let draft_comp = WorkspaceDomain::compute(&draft);
    let diff = WorkspaceDomain::diff_states(&base, &draft);

    let mut branches = imbl::OrdMap::new();
    branches.insert(
        b1,
        Box::new(ShadowBranch {
            branch_id: b1,
            agent_id: "mcp-agent".to_string(),
            base_revision: Revision(0),
            draft_state: draft,
            draft_computed: draft_comp,
            action_log: vec![],
            pending_effect: None,
            escalation: Some(RiskAssessment {
                effective_score: 75,
                decision: RiskDecision::RequireApproval,
                factors: vec![RiskFactor::BaseActionRisk { score: 75 }],
                summary: "escalated".to_string(),
            }),
            diff: diff.clone(),
            status: BranchStatus::AwaitingApproval,
        }),
    );
    let snap = Snapshot::<WorkspaceDomain> {
        revision: Revision(0),
        hlc: HlcTimestamp {
            physical_ms: 1_000,
            logical: 0,
            node_id: 1,
        },
        main_state: base,
        main_computed: base_comp,
        shadow_branches: branches,
    };

    let list_text = format_branch_list(&snap);
    assert!(list_text.contains("mcp-agent"));
    assert!(list_text.contains("75/100"));

    let detail_text = format_branch_detail(&snap, b1).unwrap();
    assert!(detail_text.contains("SECURE CHROME"));
    assert!(detail_text.contains("/workspace/release_note"));

    let ev_text = format_store_event(&StoreEvent::ApprovalRequired {
        branch_id: b1,
        agent_id: "mcp-agent".to_string(),
        effect_id: None,
        risk_score: 75,
        risk_factors: vec![],
        summary: "Lock workspace".to_string(),
        diff: StateDiff::default(),
    });
    assert!(ev_text.contains("APPROVAL REQUIRED"));
}

/// 回帰テスト：永続データ構造（`imbl`）の中間挿入・削除・ノード分割・構造共有下の変更が
/// Stacked Borrows 違反（UB）を起こさないことを Miri で検証する。
/// 旧依存の `im 15.1`（`sized-chunks 0.6.5`）では `Chunk::insert` のシフト処理で UB が発生していた。
#[test]
fn miri_persistent_collections_shift_split_and_structural_sharing() {
    // 逆順＋交互挿入で既存要素のシフトを強制し、チャンク容量（64）超えでノード分割も発生させる
    let mut map: imbl::OrdMap<u32, String> = imbl::OrdMap::new();
    for i in (0..80u32).rev().filter(|i| i % 2 == 0) {
        map.insert(i, format!("v{i}"));
    }
    for i in (0..80u32).filter(|i| i % 2 == 1) {
        map.insert(i, format!("v{i}"));
    }
    assert_eq!(map.len(), 80);
    assert_eq!(
        map.keys().copied().collect::<Vec<_>>(),
        (0..80).collect::<Vec<_>>()
    );

    // 構造共有したフォークを変更しても元は不変（Copy-on-Write）
    let snapshot = map.clone();
    for i in (10..70u32).step_by(3) {
        map.remove(&i);
    }
    map.insert(1_000, "tail".to_string());
    assert_eq!(snapshot.len(), 80);
    assert_eq!(snapshot.get(&10).map(String::as_str), Some("v10"));
    assert!(!map.contains_key(&10));
    assert_eq!(map.len(), 80 - 20 + 1);

    // Vector の先頭・末尾・中間操作とフォーク
    let mut vector: imbl::Vector<u32> = (0..70).collect();
    let fork = vector.clone();
    vector.push_front(999);
    vector.insert(35, 555);
    vector.remove(10);
    vector.push_back(777);
    assert_eq!(fork.len(), 70);
    assert_eq!(fork[10], 10);
    assert_eq!(vector.len(), 72);
    assert_eq!(vector.front(), Some(&999));
    assert_eq!(vector.back(), Some(&777));
}

#[test]
fn miri_taffy_retained_layout_dirty_update_and_secure_chrome_hit_test() {
    let base = WorkspaceDomain::initial_state();
    let base_comp = WorkspaceDomain::compute(&base);
    let view_main_only = WorkspaceDomain::project_view(&base, &base_comp, None, false);

    let mut engine = RetainedLayoutEngine::new();

    // 1. 初回同期（Layer 0 のみ）
    let s1 = engine
        .sync_and_compute(&view_main_only, 1280.0, 720.0)
        .unwrap();
    assert!(s1.created_nodes > 0);
    assert!(s1.layout_recomputed);
    assert!(!engine.has_secure_chrome());

    let root_rect = engine.node_rect("root:workspace").unwrap().rect;
    assert!((root_rect.width - 1280.0).abs() < 0.01);
    assert!((root_rect.height - 720.0).abs() < 0.01);
    let ndc = root_rect.to_ndc(1280.0, 720.0);
    assert!((ndc[0] - (-1.0)).abs() < 0.01);
    assert!((ndc[1] - 1.0).abs() < 0.01);
    assert!((ndc[2] - 1.0).abs() < 0.01);
    assert!((ndc[3] - (-1.0)).abs() < 0.01);

    // 2. 同一ツリー・同一ビューポート再同期時は再計算スキップ
    let s2 = engine
        .sync_and_compute(&view_main_only, 1280.0, 720.0)
        .unwrap();
    assert_eq!(s2.created_nodes, 0);
    assert_eq!(s2.updated_nodes, 0);
    assert_eq!(s2.removed_nodes, 0);
    assert_eq!(s2.reused_clean_nodes, engine.computed_nodes().len());
    assert!(!s2.layout_recomputed);

    // 3. Layer 1 (ShadowOverlay) + Layer 2 (SecureChromeApprovalGate) 展開
    let draft = WorkspaceDomain::transition(
        &base,
        &WorkspaceAction::SetReleaseNote {
            note: "Taffy layout check".to_string(),
        },
    )
    .new_state;
    let draft_comp = WorkspaceDomain::compute(&draft);
    let view_with_chrome =
        WorkspaceDomain::project_view(&base, &base_comp, Some((&draft, &draft_comp)), true);

    let s3 = engine
        .sync_and_compute(&view_with_chrome, 1280.0, 720.0)
        .unwrap();
    assert!(s3.reused_clean_nodes > 0);
    assert!(s3.created_nodes > 0);
    assert!(s3.layout_recomputed);
    assert!(engine.has_secure_chrome());
    assert_eq!(engine.computed_nodes().last().unwrap().layer_tag, 2);

    // 4. Secure Chrome 内の Approve ボタン中心へのヒットテストが成功
    let approve_rect = engine.node_rect("kernel:btn_approve").unwrap().rect;
    let cx = approve_rect.x + approve_rect.width * 0.5;
    let cy = approve_rect.y + approve_rect.height * 0.5;
    let hit = engine
        .hit_test_interactive(cx, cy)
        .expect("approve button should be clickable");
    assert_eq!(hit.node_id, "kernel:btn_approve");
    assert_eq!(hit.layer_tag, 2);
    assert!(hit.local_x > 0.0 && hit.local_y > 0.0);

    // 5. Secure Chrome 展開中は Layer 0 ボタンへのクリックがモーダル遮断される
    let add_rect = engine.node_rect("btn:workspace.add_task").unwrap().rect;
    let add_center_x = add_rect.x + add_rect.width * 0.5;
    let add_center_y = add_rect.y + add_rect.height * 0.5;
    assert!(
        engine
            .hit_test_interactive(add_center_x, add_center_y)
            .is_none()
    );

    // 6. Secure Chrome 解除後は背景 Layer 0 ボタンが再びクリック可能に復帰
    let s4 = engine
        .sync_and_compute(&view_main_only, 1280.0, 720.0)
        .unwrap();
    assert!(s4.removed_nodes > 0);
    assert!(!engine.has_secure_chrome());
    let hit_main = engine
        .hit_test_interactive(add_center_x, add_center_y)
        .expect("Layer 0 button should be clickable once Secure Chrome closes");
    assert_eq!(hit_main.node_id, "btn:workspace.add_task");
    assert_eq!(hit_main.layer_tag, 0);

    // 7. エラー系（不正ビューポート・重複 ID）
    assert!(matches!(
        engine.sync_and_compute(&view_main_only, 0.0, 720.0),
        Err(LayoutError::InvalidViewport { .. })
    ));

    let dup_tree = ViewNodeIr {
        id: "dup".to_string(),
        kind: "RootWindow".to_string(),
        label: "root".to_string(),
        enabled: true,
        layer_tag: 0,
        diff_badge: None,
        children: vec![ViewNodeIr {
            id: "dup".to_string(),
            kind: "ActionButton".to_string(),
            label: "child".to_string(),
            enabled: true,
            layer_tag: 0,
            diff_badge: None,
            children: vec![],
        }],
    };
    assert!(matches!(
        engine.sync_and_compute(&dup_tree, 800.0, 600.0),
        Err(LayoutError::DuplicateNodeId(id)) if id == "dup"
    ));
}

#[test]
fn miri_scene_ir_buckets_diff_overlay_secure_chrome_and_spoof_rejection() {
    let base = WorkspaceDomain::initial_state();
    let base_comp = WorkspaceDomain::compute(&base);
    let view_main_only = WorkspaceDomain::project_view(&base, &base_comp, None, false);

    let mut engine = RetainedLayoutEngine::new();
    engine
        .sync_and_compute(&view_main_only, 1280.0, 720.0)
        .unwrap();

    let builder = SceneIrBuilder::default();

    // 1. Main-only シーン：Shadow/Secure Chrome は空、GPU バイト列長が厳密一致
    let main_frame = builder
        .build_frame(engine.computed_nodes(), 1280.0, 720.0, false, 0)
        .unwrap();
    assert_ne!(main_frame.buckets.main_layer, []);
    assert_eq!(main_frame.buckets.shadow_diff_layer.len(), 0);
    assert_eq!(main_frame.buckets.secure_chrome_layer.len(), 0);
    assert!(!main_frame.diff_summary.secure_chrome_injected);
    assert_eq!(
        main_frame.to_gpu_bytes().len(),
        main_frame.instance_count() * QUAD_INSTANCE_BYTE_SIZE
    );

    // 2. Shadow で release_note を記入し publish_release が活性化 + Secure Chrome 注入
    let draft = WorkspaceDomain::transition(
        &base,
        &WorkspaceAction::SetReleaseNote {
            note: "Enable publish button".to_string(),
        },
    )
    .new_state;
    let draft_comp = WorkspaceDomain::compute(&draft);
    let view_shadow_chrome =
        WorkspaceDomain::project_view(&base, &base_comp, Some((&draft, &draft_comp)), true);
    engine
        .sync_and_compute(&view_shadow_chrome, 1280.0, 720.0)
        .unwrap();

    let full_frame = builder
        .build_frame(engine.computed_nodes(), 1280.0, 720.0, true, 1)
        .unwrap();
    assert!(
        full_frame
            .diff_summary
            .changed_button_ids
            .iter()
            .any(|id| id == "btn:workspace.publish_release")
    );
    assert!(full_frame.diff_summary.secure_chrome_injected);
    assert!(
        full_frame
            .buckets
            .shadow_diff_layer
            .iter()
            .all(|q| (q.flags & QUAD_FLAG_HATCH_PATTERN) != 0)
    );

    // レイヤー順序が単調非減少（0 -> 1 -> 2）で、最後尾4枚がカーネル警告枠であることを検証
    let mut prev_layer = 0_u32;
    for q in &full_frame.instances {
        assert!(q.layer_tag >= prev_layer);
        prev_layer = q.layer_tag;
    }
    let tail_start = full_frame.instances.len().saturating_sub(4);
    for q in &full_frame.instances[tail_start..] {
        assert_eq!(q.layer_tag, LAYER_SECURE_CHROME);
        assert_ne!(q.flags & QUAD_FLAG_SECURE_FRAME, 0);
    }
    assert_eq!(
        full_frame.to_gpu_bytes().len(),
        full_frame.instance_count() * QUAD_INSTANCE_BYTE_SIZE
    );

    // 3. スプーフィング防御: 非 "kernel:" ノードが layer_tag >= 2 を名乗ったら即拒否
    let spoofed = vec![ComputedNodeRect {
        id: "app:fake_approve".to_string(),
        kind: "KernelButton".to_string(),
        label: "Fake Approve".to_string(),
        enabled: true,
        layer_tag: 2,
        diff_badge: None,
        rect: LayoutRect {
            x: 0.0,
            y: 0.0,
            width: 100.0,
            height: 40.0,
        },
        z_order: 0,
    }];
    assert!(matches!(
        builder.build_frame(&spoofed, 1280.0, 720.0, true, 0),
        Err(SceneError::SpoofedSecureChrome { node_id }) if node_id == "app:fake_approve"
    ));

    // 4. 不正ビューポート拒否
    assert!(matches!(
        builder.build_frame(engine.computed_nodes(), 0.0, 720.0, false, 0),
        Err(SceneError::InvalidViewport { .. })
    ));
}

#[test]
fn miri_compositor_dirty_tracker_and_wgsl_contract() {
    let mut tracker = DirtyFrameTracker::default();
    assert!(tracker.needs_render(Revision(0), 0, (1280, 720)));

    tracker.record_rendered(Revision(0), 0, (1280, 720), 12);
    assert!(!tracker.needs_render(Revision(0), 0, (1280, 720)));
    tracker.record_skipped();
    assert_eq!(tracker.stats().frames_rendered, 1);
    assert_eq!(tracker.stats().frames_skipped_clean, 1);
    assert_eq!(tracker.stats().last_instance_count, 12);

    // リビジョン変化・Shadow フィンガープリント変化・リサイズはいずれも再描画を要求
    assert!(tracker.needs_render(Revision(1), 0, (1280, 720)));
    assert!(tracker.needs_render(Revision(0), 42, (1280, 720)));
    assert!(tracker.needs_render(Revision(0), 0, (800, 600)));

    // WGSL シェーダ契約の検証
    assert!(GpuCompositor::SHADER_WGSL.contains("fn vs_main"));
    assert!(GpuCompositor::SHADER_WGSL.contains("fn fs_main"));
    assert!(GpuCompositor::SHADER_WGSL.contains("ndc_bounds"));
    assert!(GpuCompositor::SHADER_WGSL.contains("layer_tag"));

    // RenderedFrame::pixel_at の境界チェック
    let frame = RenderedFrame {
        width: 2,
        height: 2,
        rgba_pixels: vec![
            10, 20, 30, 255, // (0, 0)
            40, 50, 60, 255, // (1, 0)
            70, 80, 90, 255, // (0, 1)
            100, 110, 120, 255, // (1, 1)
        ],
        instance_count: 1,
        secure_chrome_active: false,
    };
    assert_eq!(frame.pixel_at(0, 0), Some([10, 20, 30, 255]));
    assert_eq!(frame.pixel_at(1, 1), Some([100, 110, 120, 255]));
    assert_eq!(frame.pixel_at(2, 0), None);
    assert_eq!(frame.pixel_at(0, 2), None);
}

#[os_ui_macros::ui_component(domain = "release_gate", runtime = os_core_runtime)]
mod release_gate_component {
    use os_core_runtime::capability::SideEffectLevel;
    use serde::{Deserialize, Serialize};
    use serde_json::json;

    #[state]
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub(super) struct GateState {
        pub(super) locked: bool,
        pub(super) approvals: u32,
        pub(super) tests_passed: bool,
        pub(super) notes_ready: bool,
    }

    #[computed]
    fn can_edit(state: &GateState) -> bool {
        !state.locked
    }

    #[computed]
    fn has_quorum(state: &GateState) -> bool {
        state.approvals >= 2
    }

    #[computed]
    fn tests_ok(state: &GateState) -> bool {
        state.tests_passed
    }

    #[computed]
    fn docs_ok(state: &GateState) -> bool {
        state.notes_ready
    }

    #[computed(deps(can_edit, has_quorum))]
    fn governance_ok(_state: &GateState, can_edit: &bool, has_quorum: &bool) -> bool {
        *can_edit && *has_quorum
    }

    #[computed(deps(tests_ok, docs_ok))]
    fn verification_ok(_state: &GateState, tests_ok: &bool, docs_ok: &bool) -> bool {
        *tests_ok && *docs_ok
    }

    #[computed(deps(governance_ok, verification_ok))]
    fn ready_to_publish(_state: &GateState, governance_ok: &bool, verification_ok: &bool) -> bool {
        *governance_ok && *verification_ok
    }

    #[actions]
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub(super) enum GateAction {
        #[action(
            tool = "release_gate.inspect",
            label = "Inspect Gate",
            description = "Read-only release gate inspection",
            side_effect = SideEffectLevel::ReadOnly,
            guard = true,
            guard_reason = "always allowed",
            schema = json!({ "type": "object", "properties": {} }),
        )]
        Inspect,
        #[action(
            tool = "release_gate.mark_tests",
            label = "Mark Tests",
            description = "Update verification status",
            side_effect = SideEffectLevel::Reversible,
            guard = computed.can_edit,
            guard_reason = "gate is locked",
            schema = json!({ "type": "object", "properties": { "passed": { "type": "boolean" } } }),
        )]
        MarkTests(bool),
        #[action(
            tool = "release_gate.publish",
            label = "Publish Release",
            description = "Irreversible publish trigger",
            side_effect = SideEffectLevel::Irreversible,
            guard = computed.ready_to_publish,
            guard_reason = "release prerequisites not met",
            schema = json!({ "type": "object", "properties": {} }),
        )]
        Publish {},
    }
}

#[test]
fn miri_ui_component_macro_dag_dual_projection_and_scene_ir() {
    use release_gate_component::{
        COMPUTED_DAG_LEVELS, DOMAIN_NAME, GateAction, GateState, action_side_effect,
        action_tool_name, check_guard, evaluate_computed, project_mcp_tools, project_view_tree,
    };

    assert_eq!(DOMAIN_NAME, "release_gate");
    assert_eq!(
        COMPUTED_DAG_LEVELS,
        &[
            &["can_edit", "has_quorum", "tests_ok", "docs_ok"][..],
            &["governance_ok", "verification_ok"][..],
            &["ready_to_publish"][..],
        ]
    );

    let base = GateState {
        locked: false,
        approvals: 2,
        tests_passed: false,
        notes_ready: true,
    };
    let ready = GateState {
        tests_passed: true,
        ..base.clone()
    };
    let locked = GateState {
        locked: true,
        ..ready.clone()
    };

    let c_base = evaluate_computed(&base);
    let c_ready = evaluate_computed(&ready);
    let c_locked = evaluate_computed(&locked);

    assert!(c_base.can_edit);
    assert!(c_base.governance_ok);
    assert!(!c_base.verification_ok);
    assert!(!c_base.ready_to_publish);
    assert!(c_ready.verification_ok);
    assert!(c_ready.ready_to_publish);
    assert!(!c_locked.can_edit);
    assert!(!c_locked.ready_to_publish);

    assert_eq!(
        action_side_effect(&GateAction::Inspect),
        SideEffectLevel::ReadOnly
    );
    assert_eq!(
        action_tool_name(&GateAction::MarkTests(true)),
        "release_gate.mark_tests"
    );

    // Dual Projection 一致性チェック (locked / base / ready の全状態)
    let sample_actions = [
        ("release_gate.inspect", GateAction::Inspect),
        ("release_gate.mark_tests", GateAction::MarkTests(true)),
        ("release_gate.publish", GateAction::Publish {}),
    ];
    for (st, comp) in [(&locked, &c_locked), (&base, &c_base), (&ready, &c_ready)] {
        let mcp = project_mcp_tools(st, comp);
        let tree = project_view_tree(st, comp, 0, "Main", None);
        assert_eq!(tree.id, "root:release_gate");
        assert_eq!(mcp.len(), 3);
        assert_eq!(tree.children.len(), 3);
        for ((tool_name, action), (mcp_spec, btn)) in sample_actions
            .iter()
            .zip(mcp.iter().zip(tree.children.iter()))
        {
            assert_eq!(mcp_spec.name, *tool_name);
            assert_eq!(btn.id, format!("btn:{tool_name}"));
            assert_eq!(mcp_spec.guard_passed, btn.enabled);
            assert_eq!(mcp_spec.guard_passed, check_guard(st, comp, action).is_ok());
        }
    }

    // project_view_tree -> RetainedLayoutEngine -> SceneIrBuilder パイプライン検証
    let main_tree = project_view_tree(&base, &c_base, 0, "Main Gate", None);
    let shadow_tree = project_view_tree(&ready, &c_ready, 1, "Shadow Draft", Some("+1".into()));
    let screen = ViewNodeIr {
        id: "root:screen".to_string(),
        kind: "Screen".to_string(),
        label: "Release Screen".to_string(),
        enabled: true,
        layer_tag: 0,
        diff_badge: None,
        children: vec![main_tree, shadow_tree],
    };

    let mut layout = RetainedLayoutEngine::new();
    layout
        .sync_and_compute(&screen, 1280.0, 720.0)
        .expect("macro ViewNodeIr tree must lay out without ID collisions");

    let builder = SceneIrBuilder::default();
    let frame = builder
        .build_frame(layout.computed_nodes(), 1280.0, 720.0, true, 1)
        .expect("macro SceneFrame must build without Secure Chrome spoof errors");

    assert_eq!(
        frame.diff_summary.changed_button_ids,
        vec!["btn:release_gate.publish".to_string()]
    );
    assert!(frame.diff_summary.secure_chrome_injected);
    assert!(
        frame
            .buckets
            .shadow_diff_layer
            .iter()
            .any(|q| (q.flags & QUAD_FLAG_HATCH_PATTERN) != 0)
    );
    assert_ne!(frame.buckets.secure_chrome_layer.len(), 0);
}

#[test]
fn miri_mini_app_pointer_routing_and_secure_chrome_exclusivity() {
    let main_state = WorkspaceDomain::initial_state();
    let main_computed = WorkspaceDomain::compute(&main_state);
    let snap = Snapshot {
        revision: Revision(0),
        hlc: HlcTimestamp::new(1),
        main_state: main_state.clone(),
        main_computed: main_computed.clone(),
        shadow_branches: imbl::OrdMap::new(),
    };
    let mut session = MiniAppSessionState::default();

    let dummy_rect = LayoutRect {
        x: 10.0,
        y: 10.0,
        width: 120.0,
        height: 40.0,
    };

    // 1. 通常時: No hit
    assert_eq!(
        route_pointer_click(None, &snap, &mut session),
        MiniAppCommand::NoHit
    );

    // 2. Layer 0 有効ボタン -> HumanAction
    let hit_add = HitTestResult {
        node_id: "btn:workspace.add_task".to_string(),
        kind: "ActionButton".to_string(),
        label: "Add Task".to_string(),
        layer_tag: 0,
        enabled: true,
        rect: dummy_rect,
        local_x: 10.0,
        local_y: 10.0,
    };
    assert_eq!(
        route_pointer_click(Some(&hit_add), &snap, &mut session),
        MiniAppCommand::HumanAction(WorkspaceAction::AddTask {
            id: "H-1".to_string(),
            title: "Human UI task #1".to_string(),
            priority: 2,
        })
    );

    // 3. Layer 0 無効ボタン -> IgnoredDisabled
    let hit_disabled_pub = HitTestResult {
        node_id: "btn:workspace.publish_release".to_string(),
        kind: "ActionButton".to_string(),
        label: "Publish".to_string(),
        layer_tag: 0,
        enabled: false,
        rect: dummy_rect,
        local_x: 5.0,
        local_y: 5.0,
    };
    assert_eq!(
        route_pointer_click(Some(&hit_disabled_pub), &snap, &mut session),
        MiniAppCommand::IgnoredDisabled {
            node_id: "btn:workspace.publish_release".to_string(),
        }
    );

    // 4. Layer 1 プレビューオーバーレイ -> IgnoredShadowPreview
    let hit_shadow = HitTestResult {
        node_id: "shadow:btn:workspace.add_task".to_string(),
        kind: "ActionButton".to_string(),
        label: "Add Task".to_string(),
        layer_tag: 1,
        enabled: true,
        rect: dummy_rect,
        local_x: 5.0,
        local_y: 5.0,
    };
    assert_eq!(
        route_pointer_click(Some(&hit_shadow), &snap, &mut session),
        MiniAppCommand::IgnoredShadowPreview {
            node_id: "shadow:btn:workspace.add_task".to_string(),
        }
    );

    // 5. AwaitingApproval 時: Layer 2 以外はすべて BlockedBySecureChrome（クリック透過ゼロ）
    let bid = BranchId(Uuid::from_u128(0xABCD_1234));
    let mut branches = imbl::OrdMap::new();
    branches.insert(
        bid,
        Box::new(ShadowBranch {
            branch_id: bid,
            agent_id: "ai".to_string(),
            base_revision: Revision(0),
            draft_state: main_state,
            draft_computed: main_computed,
            action_log: Vec::new(),
            pending_effect: None,
            escalation: None,
            diff: StateDiff::default(),
            status: BranchStatus::AwaitingApproval,
        }),
    );
    let armed_snap = Snapshot {
        shadow_branches: branches,
        ..snap
    };

    assert_eq!(
        route_pointer_click(Some(&hit_add), &armed_snap, &mut session),
        MiniAppCommand::BlockedBySecureChrome {
            hit_node_id: Some("btn:workspace.add_task".to_string()),
        }
    );
    assert_eq!(
        route_pointer_click(None, &armed_snap, &mut session),
        MiniAppCommand::BlockedBySecureChrome { hit_node_id: None }
    );

    let hit_approve = HitTestResult {
        node_id: "kernel:btn_approve".to_string(),
        kind: "KernelButton".to_string(),
        label: "Approve".to_string(),
        layer_tag: 2,
        enabled: true,
        rect: dummy_rect,
        local_x: 10.0,
        local_y: 10.0,
    };
    assert_eq!(
        route_pointer_click(Some(&hit_approve), &armed_snap, &mut session),
        MiniAppCommand::ApproveBranch(bid)
    );

    let hit_reject = HitTestResult {
        node_id: "kernel:btn_reject".to_string(),
        kind: "KernelButton".to_string(),
        label: "Reject".to_string(),
        layer_tag: 2,
        enabled: true,
        rect: dummy_rect,
        local_x: 10.0,
        local_y: 10.0,
    };
    assert_eq!(
        route_pointer_click(Some(&hit_reject), &armed_snap, &mut session),
        MiniAppCommand::RejectBranch(bid)
    );
}

#[test]
fn miri_frame_snapshot_grid_averaging_parsing_and_tolerance() {
    let mut rgba = vec![0u8; 4 * 4 * 4];
    for y in 0..4 {
        for x in 0..4 {
            let offset = (y * 4 + x) * 4;
            let color = match (x < 2, y < 2) {
                (true, true) => [255, 0, 0, 255],
                (false, true) => [0, 255, 0, 255],
                (true, false) => [0, 0, 255, 255],
                (false, false) => [255, 255, 255, 255],
            };
            rgba[offset..offset + 4].copy_from_slice(&color);
        }
    }

    let sig = FrameSignature::from_rgba(4, 4, &rgba, 2, 2).expect("valid signature");
    assert_eq!(sig.cell(0, 0), Some([255, 0, 0, 255]));
    assert_eq!(sig.cell(1, 0), Some([0, 255, 0, 255]));
    assert_eq!(sig.cell(0, 1), Some([0, 0, 255, 255]));
    assert_eq!(sig.cell(1, 1), Some([255, 255, 255, 255]));
    assert_eq!(sig.cell(2, 0), None);

    let text = sig.to_text();
    let expected_text = "# penumbra frame snapshot v1\n\
                         source 4x4\n\
                         grid 2x2\n\
                         ff0000ff 00ff00ff\n\
                         0000ffff ffffffff\n";
    assert_eq!(text, expected_text);

    let parsed = FrameSignature::parse(&text).expect("parse must succeed");
    assert_eq!(parsed, sig);

    // 大文字 hex や CRLF も正常にパースできることを確認
    let uppercase_crlf = "# penumbra frame snapshot v1\r\n\
                          source 4x4\r\n\
                          grid 2x2\r\n\
                          FF0000FF 00FF00FF\r\n\
                          0000FFFF FFFFFFFF\r\n";
    let parsed_upper = FrameSignature::parse(uppercase_crlf).expect("parse uppercase CRLF");
    assert_eq!(parsed_upper, sig);

    let default_tol = SnapshotTolerance::default();

    let diff_self = sig.compare(&parsed, &default_tol);
    assert!(diff_self.passed(&default_tol));
    assert_eq!(diff_self.mismatched_cells.len(), 0);
    assert_eq!(diff_self.max_channel_delta, 0);

    let mut close_sig = sig.clone();
    close_sig.cells[0] = [240, 5, 0, 255];
    let diff_close = sig.compare(&close_sig, &default_tol);
    assert!(diff_close.passed(&default_tol));
    assert_eq!(diff_close.mismatched_cells.len(), 0);
    assert_eq!(diff_close.max_channel_delta, 15);

    let mut over_sig = sig.clone();
    over_sig.cells[0] = [200, 0, 0, 255];
    let diff_over = sig.compare(&over_sig, &default_tol);
    assert_eq!(diff_over.mismatched_cells.len(), 1);
    assert_eq!(diff_over.max_channel_delta, 55);
    assert!(diff_over.passed(&default_tol));

    let mut corrupt_sig = sig.clone();
    corrupt_sig.cells[0] = [100, 0, 0, 255];
    let diff_corrupt = sig.compare(&corrupt_sig, &default_tol);
    assert!(!diff_corrupt.passed(&default_tol));
    assert_eq!(diff_corrupt.max_channel_delta, 155);

    assert!(matches!(
        FrameSignature::from_rgba(4, 4, &rgba[..10], 2, 2),
        Err(SnapshotError::PixelBufferSize {
            expected: 64,
            actual: 10
        })
    ));

    assert!(matches!(
        FrameSignature::from_rgba(4, 4, &rgba, 0, 2),
        Err(SnapshotError::InvalidGrid {
            cols: 0,
            rows: 2,
            width: 4,
            height: 4
        })
    ));
    assert!(matches!(
        FrameSignature::from_rgba(4, 4, &rgba, 5, 2),
        Err(SnapshotError::InvalidGrid {
            cols: 5,
            rows: 2,
            width: 4,
            height: 4
        })
    ));

    assert!(matches!(
        FrameSignature::parse("invalid header line\n"),
        Err(SnapshotError::Parse { line: 1, .. })
    ));
    assert!(matches!(
        FrameSignature::parse("# penumbra frame snapshot v1\nsource invalid\n"),
        Err(SnapshotError::Parse { line: 2, .. })
    ));
    assert!(matches!(
        FrameSignature::parse("# penumbra frame snapshot v1\nsource 4x4\ngrid 2x2\nFF0000FF\n"),
        Err(SnapshotError::Parse { .. })
    ));
}
