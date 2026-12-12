//! 複数のアプリを並べた画面を GPU で描画し、カードが描かれ、変化がなければ描き直さないことを確かめる。

use penumbra_compositor::gpu_compositor::{CompositorError, GpuCompositor};
use penumbra_core::core_types::StateDomain;
use penumbra_demo::WorkspaceDomain;
use penumbra_scene::workspace::{AppFrame, WorkspaceFrame};

fn app(app_id: &str, focused: bool) -> AppFrame {
    let state = WorkspaceDomain::initial_state();
    let computed = WorkspaceDomain::compute(&state);
    AppFrame {
        app_id: app_id.to_string(),
        title: format!("Workspace {app_id}"),
        view: WorkspaceDomain::project_view(&state, &computed, None, false),
        awaiting_approval: false,
        diff_count: 0,
        focused,
        stopped: false,
    }
}

fn frame_of(apps: &[AppFrame]) -> WorkspaceFrame {
    WorkspaceFrame {
        apps: apps.to_vec(),
        launcher: Vec::new(),
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires wgpu GPU/driver unsupported under Miri")]
async fn two_app_cards_are_drawn_and_redrawn_only_on_change() {
    let mut compositor = match GpuCompositor::new_headless().await {
        Ok(c) => c,
        Err(CompositorError::NoAdapterAvailable) => return,
        Err(err) => panic!("unexpected wgpu headless initialization error: {err}"),
    };
    let apps = frame_of(&[app("alpha", true), app("beta", false)]);
    let (w, h) = (1280, 720);

    let frame = compositor
        .render_workspace(&apps, 1, w, h, true)
        .await
        .unwrap()
        .expect("forced render");
    // A point inside each card, below its buttons, differs from the background.
    let layout = compositor.layout_engine();
    let background = frame.pixel_at(2, 2).unwrap();
    for id in ["card:alpha", "card:beta"] {
        let r = layout.node_rect(id).unwrap().rect;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let p = frame
            .pixel_at((r.x + 30.0) as u32, (r.y + r.height - 30.0) as u32)
            .unwrap();
        assert_ne!(p, background, "{id} is drawn");
    }
    let alpha = layout
        .node_rect("app:alpha/btn:workspace.add_task")
        .unwrap();
    let beta = layout.node_rect("app:beta/btn:workspace.add_task").unwrap();
    assert!(alpha.rect.x < beta.rect.x);

    // Same fingerprint: skipped. A new fingerprint: drawn again.
    assert!(!compositor.workspace_needs_render(1, w, h));
    assert!(
        compositor
            .render_workspace(&apps, 1, w, h, false)
            .await
            .unwrap()
            .is_none()
    );
    assert!(compositor.workspace_needs_render(2, w, h));
    assert!(
        compositor
            .render_workspace(&apps, 2, w, h, false)
            .await
            .unwrap()
            .is_some()
    );

    // Duplicate app ids are refused.
    let dup = frame_of(&[app("alpha", true), app("alpha", false)]);
    assert!(matches!(
        compositor.render_workspace(&dup, 3, w, h, true).await,
        Err(CompositorError::Workspace(_))
    ));
}
