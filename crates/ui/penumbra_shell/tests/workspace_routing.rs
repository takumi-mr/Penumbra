//! 2 つのアプリを並べた画面で、入力が正しいアプリへ届き、承認待ちの間は承認枠だけが受けること。

use penumbra_hal::signer::SoftwareSigner;
use penumbra_scene::layout_engine::RetainedLayoutEngine;
use penumbra_scene::workspace::compose_workspace;
use penumbra_shell::MiniAppCommand;
use penumbra_shell::input::ShellKey;
use penumbra_shell::workspace::{MiniAppWorkspace, WorkspaceOutcome};
use std::sync::Arc;

fn layout(workspace: &MiniAppWorkspace) -> RetainedLayoutEngine {
    let mut engine = RetainedLayoutEngine::new();
    let tree = compose_workspace(&workspace.app_frames()).expect("valid apps");
    engine
        .sync_and_compute(&tree, 1280.0, 720.0)
        .expect("layout");
    engine
}

fn centre(engine: &RetainedLayoutEngine, id: &str) -> (f32, f32) {
    let r = engine.node_rect(id).unwrap_or_else(|| panic!("{id}")).rect;
    (r.x + r.width / 2.0, r.y + r.height / 2.0)
}

fn revision(workspace: &MiniAppWorkspace, app: usize) -> u64 {
    workspace.apps()[app]
        .runtime
        .read_view()
        .snapshot()
        .revision
        .0
}

#[tokio::test]
#[cfg_attr(miri, ignore = "runs the tokio store actors")]
async fn input_reaches_the_right_app_and_approval_is_exclusive() {
    let signer = Arc::new(SoftwareSigner::generate().expect("software signer"));
    let (mut ws, handles) = MiniAppWorkspace::spawn_demo(Some(signer));
    assert_eq!(ws.focused().app_id, "alpha");

    // 1. A click on beta's "Add Task" changes beta only, and focuses beta.
    let engine = layout(&ws);
    let (x, y) = centre(&engine, "app:beta/btn:workspace.add_task");
    let out = ws.handle_click(&engine, x, y).await.unwrap();
    assert!(
        matches!(&out, WorkspaceOutcome::Handled { app_id, command: MiniAppCommand::HumanAction(_), .. } if app_id == "beta"),
        "{out:?}"
    );
    assert_eq!(ws.focused().app_id, "beta");
    assert_eq!((revision(&ws, 0), revision(&ws, 1)), (0, 1));
    assert!(ws.status_line().starts_with("[Workspace Beta]"));

    // 2. A click on empty space in alpha's card only moves the focus.
    let card = engine.node_rect("card:alpha").unwrap().rect;
    let out = ws
        .handle_click(&engine, card.x + 20.0, card.y + card.height - 20.0)
        .await
        .unwrap();
    assert_eq!(
        out,
        WorkspaceOutcome::Focused {
            app_id: "alpha".to_string()
        }
    );

    // 3. Keys go to the focused app: alpha's AI drafts and asks to publish.
    for key in [ShellKey::AiDraft, ShellKey::AiPublish] {
        let out = ws.handle_key(key).await.unwrap();
        assert!(
            matches!(&out, WorkspaceOutcome::Handled { app_id, .. } if app_id == "alpha"),
            "{out:?}"
        );
    }
    let frames = ws.app_frames();
    assert!(frames[0].awaiting_approval && !frames[1].awaiting_approval);

    // 4. While alpha awaits approval, beta's buttons and other keys are blocked.
    let engine = layout(&ws);
    assert!(engine.node_rect("kernel:secure_chrome").is_some());
    let (x, y) = centre(&engine, "app:beta/btn:workspace.add_task");
    let out = ws.handle_click(&engine, x, y).await.unwrap();
    assert!(
        matches!(&out, WorkspaceOutcome::Handled { app_id, command: MiniAppCommand::BlockedBySecureChrome { .. }, .. } if app_id == "alpha"),
        "{out:?}"
    );
    let out = ws.handle_key(ShellKey::AiDraft).await.unwrap();
    assert!(
        matches!(
            &out,
            WorkspaceOutcome::Handled {
                command: MiniAppCommand::BlockedBySecureChrome { .. },
                ..
            }
        ),
        "{out:?}"
    );
    assert_eq!(revision(&ws, 1), 1, "beta did not change");

    // 5. The gate's Approve button approves alpha's branch.
    let alpha_before = revision(&ws, 0);
    let (x, y) = centre(&engine, "kernel:btn_approve");
    let out = ws.handle_click(&engine, x, y).await.unwrap();
    assert!(
        matches!(&out, WorkspaceOutcome::Handled { app_id, command: MiniAppCommand::ApproveBranch(_), .. } if app_id == "alpha"),
        "{out:?}"
    );
    assert!(revision(&ws, 0) > alpha_before);
    assert!(ws.app_frames().iter().all(|a| !a.awaiting_approval));
    assert_eq!(
        ws.handle_key(ShellKey::Quit).await.unwrap(),
        WorkspaceOutcome::Quit
    );

    ws.shutdown().await;
    for h in handles {
        h.await.unwrap();
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore = "runs the tokio store actors")]
async fn the_fingerprint_follows_each_app_and_the_focus() {
    let (mut ws, handles) = MiniAppWorkspace::spawn_demo(None);
    let start = ws.fingerprint();
    assert_eq!(ws.fingerprint(), start, "stable without changes");

    let engine = layout(&ws);
    let card = engine.node_rect("card:beta").unwrap().rect;
    ws.handle_click(&engine, card.x + 20.0, card.y + card.height - 20.0)
        .await
        .unwrap();
    let focused = ws.fingerprint();
    assert_ne!(focused, start, "the focus changed");

    ws.handle_key(ShellKey::AiDraft).await.unwrap();
    assert_ne!(ws.fingerprint(), focused, "beta's AI draft changed");

    ws.shutdown().await;
    for h in handles {
        h.await.unwrap();
    }
}
