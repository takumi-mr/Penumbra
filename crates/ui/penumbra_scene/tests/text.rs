//! ビットマップ文字・ボタンの名前・`Secure Chrome` の固定文言・下端の状態表示（純粋関数、Miri 検証対象）。

use penumbra_core::core_types::StateDomain;
use penumbra_demo::{WorkspaceAction, WorkspaceDomain};
use penumbra_scene::layout_engine::{ComputedNodeRect, LayoutRect, RetainedLayoutEngine};
use penumbra_scene::scene_ir::{
    LABEL_TEXT, LAYER_MAIN, LAYER_SECURE_CHROME, QUAD_FLAG_SECURE_FRAME, QuadInstance,
    SceneIrBuilder, secure_chrome_text,
};
use penumbra_scene::text::{
    STATUS_BAR_BACKGROUND, STATUS_BAR_TEXT, TextStyle, fit, glyph, push_text, wrap,
};

fn same_color(q: &QuadInstance, color: [f32; 4]) -> bool {
    q.color.map(f32::to_bits) == color.map(f32::to_bits)
}

/// `inner` の NDC 矩形が `outer` の中に収まるか（NDC は上が +）。
fn ndc_inside(inner: [f32; 4], outer: [f32; 4]) -> bool {
    let eps = 1e-4;
    inner[0] >= outer[0] - eps
        && inner[2] <= outer[2] + eps
        && inner[1] <= outer[1] + eps
        && inner[3] >= outer[3] - eps
}

#[test]
fn the_font_covers_letters_digits_and_common_marks() {
    for c in ('A'..='Z')
        .chain('0'..='9')
        .chain(".,:/-_#[]()|&'!?+=><%*".chars())
    {
        assert!(glyph(c).is_some(), "{c}");
    }
    assert_eq!(glyph('a'), glyph('A'), "lowercase is drawn as uppercase");
    assert_eq!(glyph('あ'), None);
    for c in ('A'..='Z').chain('0'..='9') {
        let rows = glyph(c).unwrap();
        assert!(rows.iter().all(|r| r >> 5 == 0), "{c} fits in 5 columns");
        assert!(rows.iter().any(|&r| r != 0), "{c} is not blank");
    }
}

#[test]
fn text_is_measured_fitted_and_wrapped() {
    let s = TextStyle::UI;
    assert!((s.width("") - 0.0).abs() < f32::EPSILON);
    assert!((s.width("A") - 10.0).abs() < f32::EPSILON);
    assert!((s.width("AB") - 22.0).abs() < f32::EPSILON);
    assert_eq!(s.max_chars(9.0), 0);
    assert_eq!(s.max_chars(10.0), 1);
    assert_eq!(s.max_chars(184.0), 15);

    assert_eq!(fit("Short", s, 184.0), "Short");
    assert_eq!(fit("ABCDEFGHIJKLMNOPQRST", s, 184.0), "ABCDEFGHIJKLM..");

    assert_eq!(
        wrap("Publish Release (Irreversible)", s, 184.0, 2),
        ["Publish Release", "(Irreversible)"]
    );
    assert_eq!(
        wrap("Toggle Workspace Lock", s, 184.0, 2),
        ["Toggle", "Workspace Lock"]
    );
    assert_eq!(
        wrap("one two three four five six seven", s, 142.0, 2),
        ["one two", "three four.."]
    );
    assert_eq!(wrap("Add Task", s, 184.0, 1), ["Add Task"]);
    assert_eq!(wrap("", s, 184.0, 2), [""]);
}

#[test]
fn glyph_pixels_in_a_row_become_one_quad() {
    let mut out = Vec::new();
    push_text(
        &mut out,
        "-",
        (0.0, 0.0),
        TextStyle::UI,
        LABEL_TEXT,
        (LAYER_MAIN, 0),
        (100.0, 100.0),
    );
    assert_eq!(out.len(), 1, "the middle row of '-' is one run");
    out.clear();
    push_text(
        &mut out,
        " ?",
        (0.0, 0.0),
        TextStyle::UI,
        LABEL_TEXT,
        (LAYER_MAIN, 0),
        (100.0, 100.0),
    );
    assert_eq!(out.len(), 7, "a space draws nothing; '?' has 7 runs");
}

#[test]
fn every_button_has_its_label_inside_it() {
    let base = WorkspaceDomain::initial_state();
    let comp = WorkspaceDomain::compute(&base);
    let view = WorkspaceDomain::project_view(&base, &comp, None, false);
    let mut engine = RetainedLayoutEngine::new();
    engine.sync_and_compute(&view, 1280.0, 720.0).unwrap();
    let frame = SceneIrBuilder::default()
        .build_frame(engine.computed_nodes(), 1280.0, 720.0, false, 0)
        .unwrap();

    let buttons: Vec<[f32; 4]> = engine
        .computed_nodes()
        .iter()
        .filter(|n| n.kind == "ActionButton")
        .map(|n| n.rect.to_ndc(1280.0, 720.0))
        .collect();
    assert_eq!(buttons.len(), 6);
    let text: Vec<&QuadInstance> = frame
        .buckets
        .main_layer
        .iter()
        .filter(|q| q.border_width_px == 0.0 && q.corner_radius_px == 0.0)
        .filter(|q| q.layer_tag == LAYER_MAIN && q.flags == 0)
        .collect();
    for button in &buttons {
        assert!(
            text.iter().any(|q| ndc_inside(q.ndc_bounds, *button)),
            "a label is drawn on {button:?}"
        );
    }
    for q in &text {
        assert!(
            buttons.iter().any(|b| ndc_inside(q.ndc_bounds, *b)),
            "text stays inside a button: {q:?}"
        );
    }
}

#[test]
fn secure_chrome_draws_fixed_kernel_text_not_the_domain_label() {
    let node = |id: &str, kind: &str, label: &str, rect: LayoutRect| ComputedNodeRect {
        id: id.to_string(),
        kind: kind.to_string(),
        label: label.to_string(),
        enabled: true,
        layer_tag: 2,
        diff_badge: None,
        rect,
        z_order: 0,
    };
    let rect = |x, w| LayoutRect {
        x,
        y: 600.0,
        width: w,
        height: 40.0,
    };
    let gate = LayoutRect {
        x: 16.0,
        y: 584.0,
        width: 1248.0,
        height: 96.0,
    };
    let nodes = |approve: &str, reject: &str, extra: &str| {
        vec![
            node(
                "kernel:secure_chrome",
                "SecureChromeApprovalGate",
                extra,
                gate,
            ),
            node(
                "kernel:btn_approve",
                "KernelButton",
                approve,
                rect(32.0, 200.0),
            ),
            node(
                "kernel:btn_reject",
                "KernelButton",
                reject,
                rect(244.0, 200.0),
            ),
            node(
                "kernel:other",
                "KernelButton",
                "Anything",
                rect(456.0, 200.0),
            ),
        ]
    };
    let builder = SceneIrBuilder::default();
    let honest = builder
        .build_frame(&nodes("Approve", "Reject", "Gate"), 1280.0, 720.0, true, 1)
        .unwrap();
    let misleading = builder
        .build_frame(
            &nodes("Cancel (safe)", "Approve & Commit", "Nothing to see"),
            1280.0,
            720.0,
            true,
            1,
        )
        .unwrap();
    assert_eq!(
        honest.instances, misleading.instances,
        "the domain's labels do not reach Layer 2"
    );

    assert_eq!(secure_chrome_text("kernel:other"), None);
    assert!(secure_chrome_text("kernel:btn_approve").is_some());
    let layer2 = &honest.buckets.secure_chrome_layer;
    assert!(layer2.iter().all(|q| q.layer_tag == LAYER_SECURE_CHROME));
    let other = rect(456.0, 200.0).to_ndc(1280.0, 720.0);
    let in_other = layer2
        .iter()
        .filter(|q| ndc_inside(q.ndc_bounds, other))
        .count();
    assert_eq!(in_other, 1, "only the unknown button's own quad, no text");
    // The warning frame stays last.
    let tail = &honest.instances[honest.instances.len() - 4..];
    assert!(tail.iter().all(|q| q.flags & QUAD_FLAG_SECURE_FRAME != 0));
}

#[test]
fn the_status_line_sits_at_the_bottom_of_layer_0() {
    let base = WorkspaceDomain::initial_state();
    let comp = WorkspaceDomain::compute(&base);
    let draft = WorkspaceDomain::transition(
        &base,
        &WorkspaceAction::SetReleaseNote {
            note: "x".to_string(),
        },
    )
    .new_state;
    let draft_comp = WorkspaceDomain::compute(&draft);
    let frame_for = |awaiting_approval: bool| {
        let view = WorkspaceDomain::project_view(
            &base,
            &comp,
            Some((&draft, &draft_comp)),
            awaiting_approval,
        );
        let mut engine = RetainedLayoutEngine::new();
        engine.sync_and_compute(&view, 800.0, 600.0).unwrap();
        SceneIrBuilder::default()
            .build_frame(engine.computed_nodes(), 800.0, 600.0, awaiting_approval, 1)
            .unwrap()
    };
    let mut frame = frame_for(false);
    assert_ne!(frame.buckets.shadow_diff_layer.len(), 0);
    let before = frame.clone();
    frame.add_status_line("Ready: [A] AI Draft | Rev 0");

    assert_eq!(
        frame.buckets.shadow_diff_layer,
        before.buckets.shadow_diff_layer
    );
    assert_eq!(
        frame.buckets.secure_chrome_layer,
        before.buckets.secure_chrome_layer
    );
    let added = &frame.buckets.main_layer[before.buckets.main_layer.len()..];
    assert!(same_color(&added[0], STATUS_BAR_BACKGROUND));
    assert!(
        (added[0].ndc_bounds[3] - (-1.0)).abs() < 1e-6,
        "at the bottom"
    );
    assert!(added[1..].iter().all(|q| same_color(q, STATUS_BAR_TEXT)));
    assert!(added.iter().all(|q| q.layer_tag == LAYER_MAIN));

    // Layer order is kept: the AI preview stays above the status line.
    let mut prev = 0;
    for q in &frame.instances {
        assert!(q.layer_tag >= prev);
        prev = q.layer_tag;
    }
    assert_eq!(
        frame.instances.len(),
        frame.buckets.main_layer.len()
            + frame.buckets.shadow_diff_layer.len()
            + frame.buckets.secure_chrome_layer.len()
    );
    assert_eq!(
        &frame.instances[frame.instances.len() - before.buckets.shadow_diff_layer.len()..],
        &before.buckets.shadow_diff_layer[..]
    );

    // While Secure Chrome awaits approval, nothing is added next to it.
    let mut approval = frame_for(true);
    let untouched = approval.clone();
    approval.add_status_line("Ready: [A] AI Draft | Rev 0");
    assert_eq!(approval, untouched);

    // A long line is cut to the screen width.
    let mut narrow = SceneIrBuilder::default()
        .build_frame(&[], 120.0, 100.0, false, 0)
        .unwrap();
    narrow.add_status_line(&"W".repeat(200));
    assert!(
        narrow
            .instances
            .iter()
            .all(|q| q.ndc_bounds.iter().all(|v| (-1.0..=1.0).contains(v)))
    );
}
