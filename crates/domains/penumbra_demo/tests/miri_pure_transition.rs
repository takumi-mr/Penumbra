//! `WorkspaceDomain` の純粋遷移・構造共有・Dual Projection の Miri 検証。

use penumbra_core::core_types::{DiffKind, StateDomain};
use penumbra_demo::{WorkspaceAction, WorkspaceDomain};
use serde_json::json;
use std::collections::BTreeSet;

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
