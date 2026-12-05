//! 物理入力の対応付けとソフトウェアカーソル（ADR-0042）。デバイス不要の純粋テスト。

use penumbra_core::core_types::{HlcTimestamp, Revision, StateDiff, StateDomain};
use penumbra_core::runtime_model::{BranchId, BranchStatus, ShadowBranch, Snapshot};
use penumbra_demo::WorkspaceDomain;
use penumbra_hal::input::{InputEvent, KeyCode, PointerButton};
use penumbra_shell::MiniAppCommand;
use penumbra_shell::cursor::draw_cursor;
use penumbra_shell::input::{KeyOutcome, PhysicalInputRouter, RoutedInput, ShellKey, key_command};

fn motion(dx: f64, dy: f64) -> InputEvent {
    InputEvent::PointerMotion { dx, dy }
}

fn key(code: KeyCode, pressed: bool) -> InputEvent {
    InputEvent::Key { key: code, pressed }
}

// ─── ポインタ ────────────────────────────────────────────────────────────────

#[test]
fn cursor_starts_centered_and_follows_relative_motion() {
    let mut router = PhysicalInputRouter::new(800, 600);
    assert_eq!(router.position(), (400.0, 300.0));
    assert_eq!(
        router.route(&motion(10.0, -20.0)),
        RoutedInput::CursorMoved { x: 410.0, y: 280.0 }
    );
    router.route(&motion(5.0, 5.0));
    assert_eq!(router.position(), (415.0, 285.0));
}

#[test]
fn cursor_is_clamped_to_the_screen() {
    let mut router = PhysicalInputRouter::new(800, 600);
    router.route(&motion(-10_000.0, -10_000.0));
    assert_eq!(router.position(), (0.0, 0.0));
    router.route(&motion(10_000.0, 10_000.0));
    assert_eq!(router.position(), (799.0, 599.0));
}

#[test]
fn absolute_motion_is_scaled_and_clamped() {
    let mut router = PhysicalInputRouter::new(800, 600);
    router.route(&InputEvent::PointerMotionAbsolute { x: 0.25, y: 0.5 });
    assert_eq!(router.position(), (200.0, 300.0));
    router.route(&InputEvent::PointerMotionAbsolute { x: 1.5, y: -0.5 });
    assert_eq!(router.position(), (799.0, 0.0));
}

#[test]
fn only_left_button_press_clicks_at_the_cursor() {
    let mut router = PhysicalInputRouter::new(800, 600);
    router.route(&motion(-100.0, 50.0));
    let press = |button, pressed| InputEvent::PointerButton { button, pressed };
    assert_eq!(
        router.route(&press(PointerButton::Left, true)),
        RoutedInput::Click { x: 300.0, y: 350.0 }
    );
    assert_eq!(
        router.route(&press(PointerButton::Left, false)),
        RoutedInput::Ignored
    );
    assert_eq!(
        router.route(&press(PointerButton::Right, true)),
        RoutedInput::Ignored
    );
    assert_eq!(
        router.route(&press(PointerButton::Other(0x113), true)),
        RoutedInput::Ignored
    );
}

#[test]
fn key_presses_map_to_shell_keys_and_releases_are_ignored() {
    let mut router = PhysicalInputRouter::new(800, 600);
    let cases = [
        (KeyCode::Q, ShellKey::Quit),
        (KeyCode::A, ShellKey::AiDraft),
        (KeyCode::P, ShellKey::AiPublish),
        (KeyCode::Y, ShellKey::Approve),
        (KeyCode::ENTER, ShellKey::Approve),
        (KeyCode::KP_ENTER, ShellKey::Approve),
        (KeyCode::N, ShellKey::Reject),
        (KeyCode::ESC, ShellKey::Reject),
    ];
    for (code, expected) in cases {
        assert_eq!(router.route(&key(code, true)), RoutedInput::Key(expected));
        assert_eq!(router.route(&key(code, false)), RoutedInput::Ignored);
    }
    // 割り当てのないキー（Z）とデバイス通知は無視
    assert_eq!(router.route(&key(KeyCode(44), true)), RoutedInput::Ignored);
    assert_eq!(
        router.route(&InputEvent::DeviceAdded {
            name: "kbd".to_string()
        }),
        RoutedInput::Ignored
    );
}

// ─── キー → コマンド ─────────────────────────────────────────────────────────

fn snapshot_with(branches: &[(u128, BranchStatus)]) -> Snapshot<WorkspaceDomain> {
    let state = WorkspaceDomain::initial_state();
    let computed = WorkspaceDomain::compute(&state);
    let mut shadow_branches = imbl::OrdMap::new();
    for (id, status) in branches {
        let branch_id = BranchId(uuid::Uuid::from_u128(*id));
        shadow_branches.insert(
            branch_id,
            Box::new(ShadowBranch::<WorkspaceDomain> {
                branch_id,
                agent_id: "agent".to_string(),
                contributors: std::collections::BTreeSet::new(),
                base_revision: Revision(0),
                draft_state: state.clone(),
                draft_computed: computed.clone(),
                action_log: Vec::new(),
                pending_effect: None,
                escalation: None,
                provenance: penumbra_core::history::Provenance::default(),
                diff: StateDiff::default(),
                status: status.clone(),
            }),
        );
    }
    Snapshot {
        revision: Revision(0),
        hlc: HlcTimestamp::new(1, 1_700_000_000_000),
        main_state: state,
        main_computed: computed,
        shadow_branches,
    }
}

#[test]
fn keys_without_a_target_map_to_fixed_commands() {
    let snap = snapshot_with(&[]);
    assert_eq!(key_command(ShellKey::Quit, &snap), KeyOutcome::Quit);
    assert_eq!(
        key_command(ShellKey::AiDraft, &snap),
        KeyOutcome::Command(MiniAppCommand::TriggerAiDraft)
    );
    assert_eq!(
        key_command(ShellKey::AiPublish, &snap),
        KeyOutcome::Command(MiniAppCommand::TriggerAiPublish)
    );
    // 承認待ちがなければ承認・却下は何もしない
    assert_eq!(key_command(ShellKey::Approve, &snap), KeyOutcome::Nothing);
    assert_eq!(key_command(ShellKey::Reject, &snap), KeyOutcome::Nothing);
}

#[test]
fn approve_and_reject_target_the_branch_awaiting_approval() {
    let snap = snapshot_with(&[
        (1, BranchStatus::Active),
        (2, BranchStatus::AwaitingApproval),
    ]);
    let awaiting = BranchId(uuid::Uuid::from_u128(2));
    assert_eq!(
        key_command(ShellKey::Approve, &snap),
        KeyOutcome::Command(MiniAppCommand::ApproveBranch(awaiting))
    );
    assert_eq!(
        key_command(ShellKey::Reject, &snap),
        KeyOutcome::Command(MiniAppCommand::RejectBranch(awaiting))
    );
}

// ─── ソフトウェアカーソル ────────────────────────────────────────────────────

fn pixel(rgba: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * width + x) * 4) as usize;
    [rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]]
}

#[test]
fn cursor_tip_is_drawn_at_the_pointer_and_transparent_cells_are_kept() {
    let (w, h) = (32, 32);
    let mut frame = vec![0x40u8; (w * h * 4) as usize];
    draw_cursor(&mut frame, (w, h), (10.0, 5.0));
    assert_eq!(
        pixel(&frame, w, 10, 5),
        [0, 0, 0, 0xff],
        "outline at the tip"
    );
    assert_eq!(
        pixel(&frame, w, 11, 7),
        [0xff, 0xff, 0xff, 0xff],
        "white fill"
    );
    assert_eq!(
        pixel(&frame, w, 9, 5),
        [0x40; 4],
        "left of the tip is untouched"
    );
    assert_eq!(
        pixel(&frame, w, 20, 5),
        [0x40; 4],
        "right of the arrow is untouched"
    );
}

#[test]
fn cursor_is_clipped_at_screen_edges() {
    let (w, h) = (8, 8);
    let mut frame = vec![0u8; (w * h * 4) as usize];
    // 右下の角では大半が画面外
    draw_cursor(&mut frame, (w, h), (7.0, 7.0));
    assert_eq!(pixel(&frame, w, 7, 7), [0, 0, 0, 0xff]);
    // 完全に画面外なら何も描かない
    let mut untouched = vec![0u8; (w * h * 4) as usize];
    draw_cursor(&mut untouched, (w, h), (100.0, -50.0));
    assert!(untouched.iter().all(|&b| b == 0));
}
