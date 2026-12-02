//! VFS のコミット DAG（`feat/vfs-history`、ADR-0081）の純粋ロジックテスト（Miri 検査対象）。
//! 封印・巻き戻し（追記型）・GC/圧縮・レプリカ復元の整合性を、正常系と拒否系の両方で検証する。

use penumbra_core::core_types::{HlcTimestamp, StateDomain};
use penumbra_core::history::{CommitMeta, CommitOrigin, Provenance};
use penumbra_core::replication::ReplicaBulk;
use penumbra_vfs::{CommitId, VfsAction, VfsDomain, VfsState, content_hash};
use std::sync::Arc;

fn hlc(ms: u64) -> HlcTimestamp {
    HlcTimestamp {
        physical_ms: ms,
        logical: 0,
        node_id: 1,
    }
}

fn human(ms: u64, message: &str) -> CommitMeta {
    CommitMeta {
        hlc: hlc(ms),
        origin: CommitOrigin::Human {
            user_id: "alice".to_string(),
        },
        approver: None,
        provenance: Provenance::default(),
        message: Some(message.to_string()),
    }
}

fn write(state: &VfsState, path: &str, content: &str) -> VfsState {
    let action = VfsAction::WriteFile {
        path: path.to_string(),
        content: content.to_string(),
        base_hash: state.files.get(path).cloned(),
    };
    let computed = VfsDomain::compute(state);
    VfsDomain::check_guard(state, &computed, &action).expect("write is allowed");
    VfsDomain::transition(state, &action).new_state
}

/// 3 コミットの履歴: v1 = {a:"one"}, v2 = {a:"two"}, v3 = {a:"two", b:"bee"}。
fn three_commits() -> VfsState {
    let s = VfsDomain::initial_state();
    let s = write(&s, "a.txt", "one").seal_commit(&human(1, "v1"));
    let s = write(&s, "a.txt", "two").seal_commit(&human(2, "v2"));
    write(&s, "b.txt", "bee").seal_commit(&human(3, "v3"))
}

#[test]
fn working_edits_stay_uncommitted_until_sealed() {
    let s = VfsDomain::initial_state();
    assert!(!s.has_uncommitted_changes(), "empty tree, no history");
    let edited = write(&s, "a.txt", "one");
    assert!(edited.has_uncommitted_changes());
    assert!(edited.history.is_empty(), "a direct edit never seals");
    let sealed = edited.seal_commit(&human(1, "first"));
    assert!(!sealed.has_uncommitted_changes());
    assert_eq!(sealed.history.len(), 1);
    let head = sealed.history.head_commit().expect("head");
    assert_eq!(head.root_tree, sealed.root_tree);
    assert_eq!(head.parents, Vec::<CommitId>::new());
    assert_eq!(head.origin.label(), "human:alice");
}

#[test]
fn commits_chain_parents_and_ids_are_content_derived() {
    let s = three_commits();
    let chain = s.history.ordered_commits();
    assert_eq!(chain.len(), 3);
    assert_eq!(chain[1].parents, vec![chain[0].id.clone()]);
    assert_eq!(chain[2].parents, vec![chain[1].id.clone()]);
    assert_eq!(s.history.head.as_ref(), Some(&chain[2].id));

    // 同じ入力は同じ ID、メタデータが違えば別 ID
    assert_eq!(three_commits().history.head, s.history.head);
    let other = write(&VfsDomain::initial_state(), "a.txt", "one").seal_commit(&human(1, "other"));
    assert_ne!(other.history.head, Some(chain[0].id.clone()));
}

#[test]
fn restore_creates_a_new_commit_and_never_rewrites_history() {
    let s = three_commits();
    let v1 = s.history.ordered_commits()[0].clone();
    let restored = s
        .restore_commit(&v1.id, &human(4, "rewind"))
        .expect("restore");

    assert_eq!(restored.root_tree, v1.root_tree);
    assert_eq!(restored.content("a.txt"), Some("one"));
    assert_eq!(restored.content("b.txt"), None);
    assert_eq!(restored.history.len(), 4, "append-only");
    let head = restored.history.head_commit().expect("head");
    assert_eq!(
        head.parents,
        vec![s.history.head.clone().expect("old head")]
    );
    for old in s.history.ordered_commits() {
        assert_eq!(restored.history.get(&old.id), Some(&old));
    }
    assert!(!restored.has_uncommitted_changes());
}

#[test]
fn restore_rejects_unknown_and_malformed_targets() {
    let s = three_commits();
    let unknown = CommitId::from_hex(&"ab".repeat(32)).expect("valid hex");
    assert!(s.restore_commit(&unknown, &human(9, "x")).is_err());
    assert!(CommitId::from_hex("zz").is_err());
    assert!(CommitId::from_hex(&"ab".repeat(31)).is_err());
    assert!(VfsDomain::restore_commit(&s, "not-hex", &human(9, "x")).is_err());
}

#[test]
fn restore_fails_when_the_target_was_compacted_away() {
    let s = three_commits();
    let v1 = s.history.ordered_commits()[0].clone();
    let compacted = s.compact_history(1).gc_blobs();
    assert_eq!(compacted.history.len(), 1);
    assert!(compacted.restore_commit(&v1.id, &human(9, "x")).is_err());
}

#[test]
fn gc_keeps_history_data_but_compaction_releases_it() {
    let s = three_commits();
    let trees = s.trees.len();
    let collected = s.gc_blobs();
    assert!(collected.trees.len() <= trees);
    for commit in s.history.ordered_commits() {
        assert!(
            collected.trees.contains_key(&commit.root_tree),
            "history trees are retained"
        );
    }
    assert!(collected.blobs.values().any(|b| b.as_bytes() == b"one"));

    let shallow = s.compact_history(1).gc_blobs();
    assert!(!shallow.blobs.values().any(|b| b.as_bytes() == b"one"));
    assert!(shallow.blobs.values().any(|b| b.as_bytes() == b"bee"));
    assert!(shallow.trees.len() < trees);
}

#[test]
fn compact_detaches_the_oldest_retained_parent() {
    let s = three_commits().compact_history(2);
    let chain = s.history.ordered_commits();
    assert_eq!(chain.len(), 2);
    assert_eq!(chain[0].parents, Vec::<CommitId>::new());
    assert_eq!(chain[1].parents, vec![chain[0].id.clone()]);
    assert_eq!(s.history.head.as_ref(), Some(&chain[1].id));
    assert!(three_commits().compact_history(0).history.is_empty());
}

#[test]
fn gc_history_drops_unreachable_commits_only() {
    let s = three_commits();
    let stray = write(&VfsDomain::initial_state(), "z.txt", "z").seal_commit(&human(7, "stray"));
    let stray_commit = stray.history.head_commit().expect("stray").clone();
    let mut orphaned = s.clone();
    orphaned
        .history
        .commits
        .insert(stray_commit.id.clone(), Arc::new(stray_commit.clone()));
    assert_eq!(orphaned.history.len(), 4);
    let cleaned = orphaned.gc_history();
    assert_eq!(cleaned.history, s.history);
    assert!(cleaned.history.get(&stray_commit.id).is_none());
}

#[test]
fn history_survives_a_serialize_and_restore_bulk_round_trip() {
    let s = three_commits();
    let entries = VfsDomain::bulk_entries(&s);
    let json = serde_json::to_string(&s).expect("serialize");
    let decoded: VfsState = serde_json::from_str(&json).expect("deserialize");
    let restored = VfsDomain::restore_bulk(decoded, entries).expect("restore bulk");
    assert_eq!(restored.history, s.history);
    assert_eq!(
        VfsDomain::merkle_leaves(&restored),
        VfsDomain::merkle_leaves(&s)
    );
    let v1 = s.history.ordered_commits()[0].id.clone();
    assert!(restored.restore_commit(&v1, &human(9, "r")).is_ok());
}

#[test]
fn restore_bulk_rejects_history_whose_blobs_or_trees_are_missing() {
    let s = three_commits();
    let json = serde_json::to_string(&s).expect("serialize");

    // 履歴のみが参照する blob（"one"）を欠落させる
    let one = content_hash("one");
    let entries: Vec<_> = VfsDomain::bulk_entries(&s)
        .into_iter()
        .filter(|e| e.key != one)
        .collect();
    let decoded: VfsState = serde_json::from_str(&json).expect("deserialize");
    assert!(VfsDomain::restore_bulk(decoded, entries).is_err());

    // 履歴が参照するツリーノードを欠落させる
    let mut stripped: VfsState = serde_json::from_str(&json).expect("deserialize");
    let v1_root = s.history.ordered_commits()[0].root_tree.clone();
    stripped.trees.remove(&v1_root);
    assert!(VfsDomain::restore_bulk(stripped, VfsDomain::bulk_entries(&s)).is_err());
}

#[test]
fn tampering_with_history_changes_the_merkle_leaves() {
    let s = three_commits();
    let mut tampered = s.clone();
    let head = tampered.history.head.clone().expect("head");
    let mut forged = tampered.history.get(&head).expect("commit").clone();
    forged.approver = Some("mallory".to_string());
    tampered.history.commits.insert(head, Arc::new(forged));
    assert_ne!(
        VfsDomain::merkle_leaves(&s),
        VfsDomain::merkle_leaves(&tampered)
    );
}

#[test]
fn list_commits_is_a_read_only_projection_of_the_history() {
    let s = three_commits();
    let out = VfsDomain::transition(&s, &VfsAction::ListCommits {});
    assert_eq!(out.new_state, s);
    let value = out.read_result.expect("read result");
    assert_eq!(value["commits"].as_array().expect("array").len(), 3);
    assert_eq!(
        value["head"].as_str(),
        s.history.head.as_ref().map(CommitId::as_str)
    );
}
