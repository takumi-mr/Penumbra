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
    let tree = compose_workspace(&workspace.frame()).expect("valid apps");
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

fn focused(workspace: &MiniAppWorkspace) -> &str {
    &workspace.focused().expect("an app is running").app_id
}

fn running(workspace: &MiniAppWorkspace) -> Vec<&str> {
    workspace.apps().iter().map(|a| a.app_id.as_str()).collect()
}

async fn click(workspace: &mut MiniAppWorkspace, id: &str) -> WorkspaceOutcome {
    let engine = layout(workspace);
    let (x, y) = centre(&engine, id);
    workspace
        .handle_click(&engine, x, y)
        .await
        .expect("the click is accepted")
}

/// Ends an app's store without the workspace asking for it, as a crash would.
async fn crash(workspace: &MiniAppWorkspace, app: usize) {
    workspace.apps()[app].runtime.store().shutdown().await;
    while !workspace.apps()[app].is_stopped() {
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore = "runs the tokio store actors")]
async fn input_reaches_the_right_app_and_approval_is_exclusive() {
    let signer = Arc::new(SoftwareSigner::generate().expect("software signer"));
    let mut ws = MiniAppWorkspace::spawn_demo(Some(signer));
    assert_eq!(focused(&ws), "alpha");

    // 1. A click on beta's "Add Task" changes beta only, and focuses beta.
    let engine = layout(&ws);
    let (x, y) = centre(&engine, "app:beta/btn:workspace.add_task");
    let out = ws.handle_click(&engine, x, y).await.unwrap();
    assert!(
        matches!(&out, WorkspaceOutcome::Handled { app_id, command: MiniAppCommand::HumanAction(_), .. } if app_id == "beta"),
        "{out:?}"
    );
    assert_eq!(focused(&ws), "beta");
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
    let frames = ws.frame().apps;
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
    assert!(ws.frame().apps.iter().all(|a| !a.awaiting_approval));
    assert_eq!(
        ws.handle_key(ShellKey::Quit).await.unwrap(),
        WorkspaceOutcome::Quit
    );

    ws.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "runs the tokio store actors")]
async fn the_fingerprint_follows_each_app_and_the_focus() {
    let mut ws = MiniAppWorkspace::spawn_demo(None);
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
}

#[tokio::test]
#[cfg_attr(miri, ignore = "runs the tokio store actors")]
async fn apps_are_launched_and_closed_from_the_screen() {
    let mut ws = MiniAppWorkspace::spawn_demo(None);
    assert_eq!(running(&ws), ["alpha", "beta"]);

    // A running app cannot be launched twice: its button is disabled.
    assert!(!matches!(
        click(&mut ws, "kernel:launch/alpha").await,
        WorkspaceOutcome::Launched { .. }
    ));

    let before = ws.fingerprint();
    assert_eq!(
        click(&mut ws, "kernel:launch/gamma").await,
        WorkspaceOutcome::Launched {
            app_id: "gamma".to_string()
        }
    );
    assert_eq!(running(&ws), ["alpha", "beta", "gamma"]);
    assert_eq!(focused(&ws), "gamma");
    assert_ne!(ws.fingerprint(), before);

    // Closing another app keeps the focus.
    assert_eq!(
        click(&mut ws, "kernel:close/alpha").await,
        WorkspaceOutcome::Closed {
            app_id: "alpha".to_string()
        }
    );
    assert_eq!(running(&ws), ["beta", "gamma"]);
    assert_eq!(focused(&ws), "gamma");

    // With every app closed, keys do nothing but quit, and apps start fresh.
    click(&mut ws, "kernel:close/gamma").await;
    click(&mut ws, "kernel:close/beta").await;
    assert!(ws.focused().is_none());
    assert!(ws.status_line().starts_with("No apps running"));
    assert_eq!(
        ws.handle_key(ShellKey::AiDraft).await.unwrap(),
        WorkspaceOutcome::Nothing
    );
    assert_eq!(
        ws.handle_key(ShellKey::Quit).await.unwrap(),
        WorkspaceOutcome::Quit
    );
    click(&mut ws, "kernel:launch/alpha").await;
    assert_eq!(running(&ws), ["alpha"]);
    assert_eq!(revision(&ws, 0), 0);

    ws.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "runs the tokio store actors")]
async fn secure_chrome_blocks_launching_and_closing() {
    let mut ws = MiniAppWorkspace::spawn_demo(None);
    // Lay out the screen before the approval is pending, as a stale frame would be.
    let stale = layout(&ws);
    ws.handle_key(ShellKey::AiDraft).await.unwrap();
    ws.handle_key(ShellKey::AiPublish).await.unwrap();

    for engine in [&stale, &layout(&ws)] {
        for id in ["kernel:launch/gamma", "kernel:close/alpha"] {
            let (x, y) = centre(engine, id);
            let out = ws.handle_click(engine, x, y).await.unwrap();
            assert!(
                matches!(
                    &out,
                    WorkspaceOutcome::Handled {
                        command: MiniAppCommand::BlockedBySecureChrome { .. },
                        ..
                    }
                ),
                "{id}: {out:?}"
            );
        }
    }
    assert_eq!(running(&ws), ["alpha", "beta"]);

    ws.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "runs the tokio store actors")]
async fn a_crashed_app_is_shown_as_stopped_and_can_be_restarted() {
    let mut ws = MiniAppWorkspace::spawn_demo(None);
    ws.handle_key(ShellKey::AiDraft).await.unwrap();
    ws.handle_key(ShellKey::AiPublish).await.unwrap();
    let stale = layout(&ws);
    let before = ws.fingerprint();

    crash(&ws, 0).await;
    assert_ne!(ws.fingerprint(), before, "a crash redraws the screen");
    let frame = ws.frame();
    assert!(frame.apps[0].stopped);
    assert!(
        !frame.apps[0].awaiting_approval,
        "a dead app does not hold Secure Chrome"
    );
    assert!(ws.status_line().contains("stopped unexpectedly"));

    // The stale Approve button approves nothing.
    let (x, y) = centre(&stale, "kernel:btn_approve");
    let out = ws.handle_click(&stale, x, y).await.unwrap();
    assert!(!matches!(out, WorkspaceOutcome::Handled { .. }), "{out:?}");
    assert_eq!(
        ws.handle_key(ShellKey::AiDraft).await.unwrap(),
        WorkspaceOutcome::Nothing
    );

    // The other app keeps working.
    click(&mut ws, "app:beta/btn:workspace.add_task").await;
    assert_eq!(revision(&ws, 1), 1);

    assert_eq!(
        click(&mut ws, "kernel:restart/alpha").await,
        WorkspaceOutcome::Restarted {
            app_id: "alpha".to_string()
        }
    );
    assert!(!ws.apps()[0].is_stopped());
    assert_eq!(running(&ws), ["alpha", "beta"]);
    assert_eq!(revision(&ws, 0), 0, "the restarted app starts fresh");

    ws.shutdown().await;
}
