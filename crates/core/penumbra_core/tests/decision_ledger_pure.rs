//! The branch decision ledger is append-only and hash-chained (`feat/approval-ledger`, ADR-0089).
//! Miri が実行できる純粋なテスト。

use penumbra_core::approval::{ApprovalRecord, ApproverKind};
use penumbra_core::core_types::HlcTimestamp;
use penumbra_core::ledger::{BranchDecision, DecisionEntry, DecisionLedger, LedgerRecord};
use penumbra_core::runtime_model::{BranchId, EffectId};
use uuid::Uuid;

fn approved(n: u128) -> DecisionEntry {
    DecisionEntry {
        hlc: HlcTimestamp {
            physical_ms: 1_000 + u64::try_from(n).expect("small"),
            logical: 0,
            node_id: 1,
        },
        branch_id: BranchId(Uuid::from_u128(n)),
        agent_id: "worker".to_string(),
        branch_digest: [u8::try_from(n).expect("small"); 32],
        decision: BranchDecision::Approved {
            approvals: vec![ApprovalRecord::from_human("alice".to_string(), None, false)],
            effect_id: Some(EffectId(Uuid::from_u128(100 + n))),
            commit: None,
        },
    }
}

fn rejected(n: u128) -> DecisionEntry {
    DecisionEntry {
        decision: BranchDecision::Rejected {
            rejected_by: "bob".to_string(),
        },
        ..approved(n)
    }
}

fn three() -> DecisionLedger {
    DecisionLedger::default()
        .append(approved(1))
        .append(rejected(2))
        .append(approved(3))
}

#[test]
fn records_chain_to_the_one_before() {
    let ledger = three();
    assert_eq!(ledger.len(), 3);
    let records: Vec<&LedgerRecord> = ledger.iter().collect();
    assert_eq!(records[0].prev, None);
    assert_eq!(records[1].prev, Some(records[0].id));
    assert_eq!(records[2].prev, Some(records[1].id));
    assert_eq!(ledger.head(), Some(&records[2].id));
    assert_eq!(ledger.verify(), Ok(()));
}

#[test]
fn appending_does_not_change_the_original() {
    let one = DecisionLedger::default().append(approved(1));
    let two = one.append(approved(2));
    assert_eq!(one.len(), 1);
    assert_eq!(two.len(), 2);
    assert!(DecisionLedger::default().is_empty());
}

#[test]
fn the_same_entries_give_the_same_ids() {
    assert_eq!(three(), three());
    assert_eq!(three().head(), three().head());
}

#[test]
fn every_part_of_an_entry_is_covered_by_the_id() {
    let base = approved(1);
    let id = LedgerRecord::compute_id(None, &base);
    let mut variants = Vec::new();
    let mut v = base.clone();
    v.agent_id = "other".to_string();
    variants.push(v);
    let mut v = base.clone();
    v.branch_digest = [0xee; 32];
    variants.push(v);
    let mut v = base.clone();
    v.hlc.logical = 7;
    variants.push(v);
    variants.push(DecisionEntry {
        decision: BranchDecision::Approved {
            approvals: Vec::new(),
            effect_id: None,
            commit: Some("ab".repeat(32)),
        },
        ..base.clone()
    });
    variants.push(rejected(1));
    for v in &variants {
        assert_ne!(LedgerRecord::compute_id(None, v), id, "{v:?}");
    }
    assert_ne!(LedgerRecord::compute_id(Some(&[1; 32]), &base), id);
}

#[test]
fn an_altered_record_fails_verification() {
    let ledger = three();
    let json = serde_json::to_string(&ledger).expect("serialize");
    // Change who rejected the second branch, keeping its id.
    let forged: DecisionLedger =
        serde_json::from_str(&json.replace("\"bob\"", "\"mallory\"")).expect("parse");
    let err = forged.verify().expect_err("tampered");
    assert!(err.contains("record 1"), "{err}");
}

#[test]
fn a_removed_or_reordered_record_fails_verification() {
    let ledger = three();
    let records: Vec<LedgerRecord> = ledger.iter().cloned().collect();
    let rebuild = |order: &[usize]| -> DecisionLedger {
        let value = serde_json::json!({
            "records": order.iter().map(|&i| &records[i]).collect::<Vec<_>>()
        });
        serde_json::from_value(value).expect("parse")
    };
    assert_eq!(rebuild(&[0, 1, 2]).verify(), Ok(()));
    assert!(rebuild(&[1, 2]).verify().is_err(), "first record removed");
    assert!(rebuild(&[0, 2]).verify().is_err(), "middle record removed");
    assert!(rebuild(&[1, 0, 2]).verify().is_err(), "records swapped");
}

#[test]
fn a_ledger_survives_a_serde_round_trip() {
    let ledger = three();
    let json = serde_json::to_string(&ledger).expect("serialize");
    let back: DecisionLedger = serde_json::from_str(&json).expect("parse");
    assert_eq!(back, ledger);
    assert_eq!(back.verify(), Ok(()));
}

#[test]
fn records_can_be_listed_per_branch() {
    let ledger = three().append(rejected(1));
    let first: Vec<_> = ledger.for_branch(BranchId(Uuid::from_u128(1))).collect();
    assert_eq!(first.len(), 2);
    assert!(matches!(
        first[0].entry.decision,
        BranchDecision::Approved { .. }
    ));
    assert!(matches!(
        first[1].entry.decision,
        BranchDecision::Rejected { .. }
    ));
    let approver = match &first[0].entry.decision {
        BranchDecision::Approved { approvals, .. } => approvals[0].approver_kind,
        BranchDecision::Rejected { .. } => unreachable!(),
    };
    assert_eq!(approver, ApproverKind::Human);
}
