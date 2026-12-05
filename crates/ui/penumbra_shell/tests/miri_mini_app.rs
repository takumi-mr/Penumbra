//! ミニアプリのポインタ経路制御と `Secure Chrome` の排他性の Miri 検証。

use penumbra_core::core_types::{HlcTimestamp, Revision, StateDiff, StateDomain};
use penumbra_core::runtime_model::{BranchId, BranchStatus, ShadowBranch, Snapshot};
use penumbra_demo::{WorkspaceAction, WorkspaceDomain};
use penumbra_scene::layout_engine::{HitTestResult, LayoutRect};
use penumbra_shell::{MiniAppCommand, MiniAppSessionState, route_pointer_click};
use uuid::Uuid;

#[test]
fn miri_mini_app_pointer_routing_and_secure_chrome_exclusivity() {
    let main_state = WorkspaceDomain::initial_state();
    let main_computed = WorkspaceDomain::compute(&main_state);
    let snap = Snapshot {
        revision: Revision(0),
        hlc: HlcTimestamp::new(1, 1_700_000_000_000),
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
            contributors: std::collections::BTreeSet::new(),
            base_revision: Revision(0),
            draft_state: main_state,
            draft_computed: main_computed,
            action_log: Vec::new(),
            pending_effect: None,
            escalation: None,
            provenance: penumbra_core::history::Provenance::default(),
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
