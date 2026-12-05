use penumbra_console::{
    ConsoleCommand, format_branch_detail, format_branch_list, format_store_event,
    parse_console_command, resolve_branch_id,
};
use penumbra_core::core_types::{HlcTimestamp, Revision, StateDiff, StateDomain};
use penumbra_core::risk::{RiskAssessment, RiskDecision, RiskFactor};
use penumbra_core::runtime_model::{BranchId, BranchStatus, ShadowBranch, Snapshot, StoreEvent};
use penumbra_demo::{WorkspaceAction, WorkspaceDomain};
use uuid::Uuid;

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
            effect_id: penumbra_core::EffectId(uid)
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
            contributors: std::collections::BTreeSet::new(),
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
            provenance: penumbra_core::history::Provenance::default(),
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
