//! 複数のアプリを 1 枚の画面にまとめる合成（純粋関数、Miri 検証対象）。

use penumbra_core::core_types::{StateDomain, ViewNodeIr};
use penumbra_demo::{WorkspaceAction, WorkspaceDomain};
use penumbra_scene::layout_engine::RetainedLayoutEngine;
use penumbra_scene::scene_ir::SceneIrBuilder;
use penumbra_scene::workspace::{
    AppFrame, WorkspaceError, approval_owner, compose_workspace, namespaced_id, split_node_id,
};

fn ids(node: &ViewNodeIr, out: &mut Vec<String>) {
    out.push(node.id.clone());
    for c in &node.children {
        ids(c, out);
    }
}

fn all_ids(node: &ViewNodeIr) -> Vec<String> {
    let mut out = Vec::new();
    ids(node, &mut out);
    out
}

/// デモのアプリの画面。`draft` なら AI のプレビュー、`awaiting` なら承認待ちを含む。
fn demo_app(app_id: &str, draft: bool, awaiting: bool) -> AppFrame {
    let base = WorkspaceDomain::initial_state();
    let comp = WorkspaceDomain::compute(&base);
    let shadow_state = WorkspaceDomain::transition(
        &base,
        &WorkspaceAction::SetReleaseNote {
            note: "draft".to_string(),
        },
    )
    .new_state;
    let shadow_comp = WorkspaceDomain::compute(&shadow_state);
    let shadow = draft.then_some((&shadow_state, &shadow_comp));
    AppFrame {
        app_id: app_id.to_string(),
        title: format!("App {app_id}"),
        view: WorkspaceDomain::project_view(&base, &comp, shadow, awaiting),
        awaiting_approval: awaiting,
        diff_count: usize::from(draft),
        focused: false,
    }
}

#[test]
fn node_ids_move_into_the_app_namespace_and_back() {
    assert_eq!(namespaced_id("alpha", "btn:x"), "app:alpha/btn:x");
    assert_eq!(
        namespaced_id("alpha", "shadow:btn:x"),
        "shadow:app:alpha/btn:x"
    );
    for id in ["btn:x", "shadow:btn:x", "panel:main_actions", "a/b"] {
        let (app, original) = split_node_id(&namespaced_id("beta-2", id)).unwrap();
        assert_eq!((app.as_str(), original.as_str()), ("beta-2", id));
    }
    assert_eq!(
        split_node_id("card:alpha"),
        Some(("alpha".to_string(), String::new()))
    );
    for id in [
        "kernel:btn_approve",
        "root:desktop",
        "btn:x",
        "app:/x",
        "app:Bad/x",
        "card:",
    ] {
        assert_eq!(split_node_id(id), None, "{id}");
    }
}

#[test]
fn each_app_becomes_a_card_with_namespaced_nodes() {
    let mut alpha = demo_app("alpha", false, false);
    alpha.focused = true;
    let beta = demo_app("beta", true, false);
    let tree = compose_workspace(&[alpha, beta]).unwrap();

    assert_eq!(tree.kind, "Desktop");
    let cards: Vec<&ViewNodeIr> = tree.children.iter().collect();
    assert_eq!(
        cards.len(),
        2,
        "no Secure Chrome without a pending approval"
    );
    assert_eq!(
        (cards[0].id.as_str(), cards[0].kind.as_str()),
        ("card:alpha", "AppCard")
    );
    assert_eq!(cards[0].label, "App alpha");
    assert!(
        cards[0].enabled && !cards[1].enabled,
        "enabled marks the focused card"
    );

    for (card, app) in cards.iter().zip(["alpha", "beta"]) {
        for id in all_ids(card).iter().skip(1) {
            let (owner, _) = split_node_id(id).unwrap_or_else(|| panic!("{id} is namespaced"));
            assert_eq!(owner, app);
        }
    }
    let beta_ids = all_ids(cards[1]);
    assert!(beta_ids.contains(&"app:beta/btn:workspace.publish_release".to_string()));
    assert!(beta_ids.contains(&"shadow:app:beta/btn:workspace.publish_release".to_string()));
}

#[test]
fn apps_cannot_bring_their_own_secure_chrome() {
    // The demo domain puts a Secure Chrome gate in its own view when awaiting approval.
    let mut alpha = demo_app("alpha", true, true);
    // An app also tries a kernel id and a kernel kind on Layer 0.
    alpha.view.children.push(ViewNodeIr {
        id: "kernel:btn_approve".to_string(),
        kind: "ActionButton".to_string(),
        label: "Approve".to_string(),
        enabled: true,
        layer_tag: 0,
        diff_badge: None,
        children: Vec::new(),
    });
    alpha.view.children.push(ViewNodeIr {
        id: "btn:fake".to_string(),
        kind: "KernelButton".to_string(),
        label: "Approve".to_string(),
        enabled: true,
        layer_tag: 0,
        diff_badge: None,
        children: Vec::new(),
    });
    // The app marks itself as not awaiting approval: no gate is drawn at all.
    alpha.awaiting_approval = false;
    let tree = compose_workspace(std::slice::from_ref(&alpha)).unwrap();
    let ids = all_ids(&tree);
    assert!(ids.iter().all(|id| !id.contains("kernel:")), "{ids:?}");
    assert!(ids.iter().all(|id| !id.ends_with("btn:fake")));

    // With a pending approval, the composer adds exactly one gate, last.
    alpha.awaiting_approval = true;
    let beta = demo_app("beta", true, true);
    let tree = compose_workspace(&[alpha, beta]).unwrap();
    let gate = tree.children.last().unwrap();
    assert_eq!(gate.id, "kernel:secure_chrome");
    assert_eq!(gate.layer_tag, 2);
    let gates = all_ids(&tree)
        .iter()
        .filter(|id| id.as_str() == "kernel:secure_chrome")
        .count();
    assert_eq!(gates, 1);
}

#[test]
fn the_first_app_awaiting_approval_owns_the_gate() {
    let apps = [
        demo_app("alpha", false, false),
        demo_app("beta", true, true),
        demo_app("gamma", true, true),
    ];
    assert_eq!(approval_owner(&apps).unwrap().app_id, "beta");
    assert!(approval_owner(&apps[..1]).is_none());
}

#[test]
fn bad_or_duplicate_app_ids_are_refused() {
    for bad in ["", "Alpha", "a/b", "kernel:x", &"x".repeat(33)] {
        assert_eq!(
            compose_workspace(&[demo_app(bad, false, false)]),
            Err(WorkspaceError::InvalidAppId(bad.to_string()))
        );
    }
    assert_eq!(
        compose_workspace(&[demo_app("a", false, false), demo_app("a", false, false)]),
        Err(WorkspaceError::DuplicateAppId("a".to_string()))
    );
}

#[test]
fn cards_share_the_screen_and_diffs_are_found_per_app() {
    let mut beta = demo_app("beta", true, false);
    beta.focused = true;
    let tree = compose_workspace(&[demo_app("alpha", false, false), beta]).unwrap();
    let mut engine = RetainedLayoutEngine::new();
    engine.sync_and_compute(&tree, 1280.0, 720.0).unwrap();
    let a = engine.node_rect("card:alpha").unwrap().rect;
    let b = engine.node_rect("card:beta").unwrap().rect;
    assert!((a.width - b.width).abs() < 0.5, "{a:?} {b:?}");
    assert!(a.x + a.width <= b.x, "side by side without overlap");
    // Every node of an app stays inside its card.
    for node in engine.computed_nodes() {
        let Some((app, original)) = split_node_id(&node.id) else {
            continue;
        };
        if original.is_empty() {
            continue;
        }
        let card = if app == "alpha" { a } else { b };
        let r = node.rect;
        assert!(
            r.x >= card.x && r.x + r.width <= card.x + card.width + 0.5,
            "{} {r:?} in {card:?}",
            node.id
        );
    }

    let frame = SceneIrBuilder::default()
        .build_frame(engine.computed_nodes(), 1280.0, 720.0, false, 1)
        .unwrap();
    assert_eq!(
        frame.diff_summary.changed_button_ids,
        ["app:beta/btn:workspace.publish_release"]
    );
}

#[test]
fn the_gate_names_the_app_it_asks_about() {
    use penumbra_scene::scene_ir::{LAYER_SECURE_CHROME, QUAD_FLAG_SECURE_FRAME};
    use penumbra_scene::text::approval_target_text;

    let apps = [
        demo_app("alpha", false, false),
        demo_app("beta", true, true),
    ];
    let tree = compose_workspace(&apps).unwrap();
    let mut engine = RetainedLayoutEngine::new();
    engine.sync_and_compute(&tree, 1280.0, 720.0).unwrap();
    let gate = engine.node_rect("kernel:secure_chrome").unwrap().rect;
    let mut frame = SceneIrBuilder::default()
        .build_frame(engine.computed_nodes(), 1280.0, 720.0, true, 1)
        .unwrap();
    let before = frame.buckets.secure_chrome_layer.len();
    let text = approval_target_text(&approval_owner(&apps).unwrap().title);
    assert_eq!(text, "REQUESTED BY App beta");
    frame.add_approval_target(gate, &text);

    let layer2 = &frame.buckets.secure_chrome_layer;
    assert!(layer2.len() > before);
    assert!(layer2.iter().all(|q| q.layer_tag == LAYER_SECURE_CHROME));
    let tail = &frame.instances[frame.instances.len() - 4..];
    assert!(tail.iter().all(|q| q.flags & QUAD_FLAG_SECURE_FRAME != 0));
    assert_eq!(
        frame.instances.len(),
        frame.buckets.main_layer.len() + frame.buckets.shadow_diff_layer.len() + layer2.len()
    );

    // Without a pending approval nothing is added.
    let mut plain = SceneIrBuilder::default()
        .build_frame(&[], 1280.0, 720.0, false, 0)
        .unwrap();
    let untouched = plain.clone();
    plain.add_approval_target(gate, &text);
    assert_eq!(plain, untouched);
}
