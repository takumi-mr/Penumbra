//! Scene パイプライン（Taffy レイアウト・Scene IR・`#[ui_component]` 連携）の Miri 検証。

use penumbra_capability::SideEffectLevel;
use penumbra_core::core_types::{StateDomain, ViewNodeIr};
use penumbra_demo::{WorkspaceAction, WorkspaceDomain};
use penumbra_scene::layout_engine::{
    ComputedNodeRect, LayoutError, LayoutRect, RetainedLayoutEngine,
};
use penumbra_scene::scene_ir::{
    LAYER_SECURE_CHROME, QUAD_FLAG_HATCH_PATTERN, QUAD_FLAG_SECURE_FRAME, QUAD_INSTANCE_BYTE_SIZE,
    SceneError, SceneIrBuilder,
};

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

#[penumbra_ui_macros::ui_component(domain = "release_gate", runtime = penumbra_store)]
mod release_gate_component {
    use penumbra_capability::SideEffectLevel;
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
