//! `OsCoreStore<VfsDomain>` 上のコミット履歴（`feat/vfs-history`、ADR-0081）の統合テスト。
//! 承認でのコミット封印・人間の直接編集の溜め込みと明示コミット・追記型の巻き戻し・
//! 複製ログによるレプリカの履歴再現を検証する。tokio ランタイムを使うため Miri 非対象。

use penumbra_capability::{
    CapabilityAuthority, CapabilityManifest, CapabilityToken, SideEffectLevel,
};
use penumbra_core::core_types::Revision;
use penumbra_core::history::CommitOrigin;
use penumbra_core::replication::{MainChange, ReplicaApply, StoreRole};
use penumbra_core::runtime_model::{DispatchOutcome, StoreError};
use penumbra_store::{OsCoreStore, StoreConfig, StoreHandle};
use penumbra_vfs::{VfsAction, VfsDomain, content_hash};
use std::sync::Arc;

fn boot(role: StoreRole) -> (StoreHandle<VfsDomain>, CapabilityToken) {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let token = auth.approve_manifest(&CapabilityManifest {
        task_name: "history test".to_string(),
        justification: "exercise VFS history".to_string(),
        requested_subject: "vfs-agent".to_string(),
        requested_actions: ["*"].into_iter().map(String::from).collect(),
        resource_prefix: "/vfs".to_string(),
        max_side_effect: SideEffectLevel::Reversible,
        ttl_ms: 60_000,
        max_effect_budget: 100,
    });
    let (store, _) = OsCoreStore::<VfsDomain>::spawn_with_config(
        auth,
        1,
        64,
        StoreConfig {
            role,
            ..StoreConfig::default()
        },
    );
    (store, token)
}

fn write(path: &str, content: &str, base: Option<&str>) -> VfsAction {
    VfsAction::WriteFile {
        path: path.to_string(),
        content: content.to_string(),
        base_hash: base.map(content_hash),
    }
}

fn branch_of(outcome: &DispatchOutcome<VfsDomain>) -> penumbra_core::BranchId {
    match outcome {
        DispatchOutcome::IsolatedInShadow { branch_id, .. }
        | DispatchOutcome::AwaitingApproval { branch_id, .. } => *branch_id,
        other => panic!("expected a shadow branch, got {other:?}"),
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
async fn human_edits_accumulate_until_an_explicit_commit() {
    let (store, _) = boot(StoreRole::Primary);
    store
        .dispatch_human("alice", write("a.txt", "one", None))
        .await
        .expect("write");
    store
        .dispatch_human("alice", write("a.txt", "two", Some("one")))
        .await
        .expect("overwrite");
    let snap = store.snapshot();
    assert!(snap.main_state.history.is_empty(), "no implicit commits");
    assert!(snap.main_computed.has_uncommitted_changes);

    store
        .commit_history("alice", Some("first".to_string()))
        .await
        .expect("commit");
    let snap = store.snapshot();
    assert_eq!(snap.main_state.history.len(), 1);
    assert!(!snap.main_computed.has_uncommitted_changes);
    let head = snap.main_state.history.head_commit().expect("head");
    assert_eq!(
        head.origin,
        CommitOrigin::Human {
            user_id: "alice".to_string()
        }
    );
    assert_eq!(head.message.as_deref(), Some("first"));
    assert_eq!(head.root_tree, snap.main_state.root_tree);
    store.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
async fn approving_a_branch_seals_a_commit_with_provenance() {
    let (store, token) = boot(StoreRole::Primary);
    let out = store
        .dispatch_agent(
            "vfs-agent",
            token.clone(),
            None,
            write("ai.txt", "by ai", None),
        )
        .await
        .expect("agent write");
    let branch = branch_of(&out);
    assert!(
        store.snapshot().main_state.history.is_empty(),
        "an agent's shadow branch never commits"
    );

    store
        .approve_branch("human", branch, None)
        .await
        .expect("approve");
    let snap = store.snapshot();
    assert_eq!(snap.main_state.content("ai.txt"), Some("by ai"));
    assert_eq!(snap.main_state.history.len(), 1);
    let head = snap.main_state.history.head_commit().expect("head");
    assert_eq!(
        head.origin,
        CommitOrigin::Agent {
            agent_id: "vfs-agent".to_string()
        }
    );
    assert_eq!(head.approver.as_deref(), Some("human"));
    assert_eq!(head.provenance.token_id, Some(token.id));
    assert_eq!(head.provenance.subject.as_deref(), Some("vfs-agent"));
    assert_eq!(head.provenance.approver.as_deref(), Some("human"));
    assert!(head.provenance.scope_digest.is_some());
    assert!(!snap.main_computed.has_uncommitted_changes);
    store.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
async fn restore_appends_a_commit_and_leaves_history_intact() {
    let (store, _) = boot(StoreRole::Primary);
    store
        .dispatch_human("alice", write("a.txt", "one", None))
        .await
        .expect("write");
    store.commit_history("alice", None).await.expect("c1");
    store
        .dispatch_human("alice", write("a.txt", "two", Some("one")))
        .await
        .expect("overwrite");
    store.commit_history("alice", None).await.expect("c2");
    let before = store.snapshot();
    let first = before.main_state.history.ordered_commits()[0].clone();

    store
        .restore_history("alice", first.id.as_str(), Some("rewind".to_string()))
        .await
        .expect("restore");
    let after = store.snapshot();
    assert_eq!(after.main_state.content("a.txt"), Some("one"));
    assert_eq!(after.main_state.history.len(), 3, "append-only");
    for old in before.main_state.history.ordered_commits() {
        assert_eq!(after.main_state.history.get(&old.id), Some(&old));
    }

    let bad = store
        .restore_history("alice", "ab".repeat(32), None)
        .await
        .expect_err("unknown commit");
    assert!(matches!(bad, StoreError::HistoryError(_)), "{bad:?}");
    let malformed = store
        .restore_history("alice", "nope", None)
        .await
        .expect_err("malformed id");
    assert!(
        matches!(malformed, StoreError::HistoryError(_)),
        "{malformed:?}"
    );
    assert_eq!(
        store.snapshot().main_state.history.len(),
        3,
        "a failed restore changes nothing"
    );
    store.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
async fn replica_replays_commits_and_restores_from_the_log() {
    let (primary, token) = boot(StoreRole::Primary);
    let (replica, _) = boot(StoreRole::Replica);
    let mut log = primary.subscribe_replication();

    primary
        .dispatch_human("alice", write("a.txt", "one", None))
        .await
        .expect("write");
    primary.commit_history("alice", None).await.expect("commit");
    let out = primary
        .dispatch_agent("vfs-agent", token, None, write("b.txt", "bee", None))
        .await
        .expect("agent");
    primary
        .approve_branch("human", branch_of(&out), None)
        .await
        .expect("approve");
    let first = primary.snapshot().main_state.history.ordered_commits()[0]
        .id
        .clone();
    primary
        .restore_history("alice", first.as_str(), None)
        .await
        .expect("restore");

    let mut kinds = Vec::new();
    while let Ok(delta) = log.try_recv() {
        kinds.push(match &delta.change {
            MainChange::Commit { .. } => "commit",
            MainChange::Restore { .. } => "restore",
            _ => "other",
        });
        let applied = replica
            .apply_replication((*delta).clone())
            .await
            .expect("replica applies the delta (digest verified)");
        assert!(matches!(applied, ReplicaApply::Applied { .. }));
    }
    assert!(kinds.contains(&"commit") && kinds.contains(&"restore"));

    let p = primary.snapshot();
    let r = replica.snapshot();
    assert_eq!(r.revision, p.revision);
    assert_eq!(r.main_state.history, p.main_state.history);
    assert_eq!(r.main_state.root_tree, p.main_state.root_tree);
    assert_ne!(p.revision, Revision(0));
    assert_eq!(primary.merkle_index().root(), replica.merkle_index().root());

    // レプリカは自分では履歴を作れない
    assert!(replica.commit_history("alice", None).await.is_err());
    primary.shutdown().await;
    replica.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
async fn a_snapshot_with_forged_history_is_rejected_by_the_replica() {
    let (primary, _) = boot(StoreRole::Primary);
    let (replica, _) = boot(StoreRole::Replica);
    primary
        .dispatch_human("alice", write("a.txt", "one", None))
        .await
        .expect("write");
    primary.commit_history("alice", None).await.expect("commit");

    let mut forged = primary.replication_snapshot();
    let head = forged.state.history.head.clone().expect("head");
    let mut commit = forged
        .state
        .history
        .get(&head)
        .expect("head commit")
        .clone();
    commit.approver = Some("mallory".to_string());
    forged.state.history.commits.insert(head, Arc::new(commit));
    let err = replica
        .reset_replica(forged)
        .await
        .expect_err("forged history must be rejected");
    assert!(
        matches!(err, StoreError::ReplicationDiverged { .. }),
        "{err:?}"
    );
    primary.shutdown().await;
    replica.shutdown().await;
}
