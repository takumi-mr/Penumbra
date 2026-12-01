//! Merkle 差分検証と HLC ベースの分散競合解決（`feat/merkle-hlc-sync`、ADR-0062）の
//! ストア統合テスト。tokio ランタイムを使うため Miri 非対象。

use penumbra_capability::CapabilityAuthority;
use penumbra_core::conflict::StampedAction;
use penumbra_core::core_types::{HlcTimestamp, Revision};
use penumbra_core::replication::{ReplicaApply, StoreRole};
use penumbra_core::runtime_model::Origin;
use penumbra_demo::{WorkspaceAction, WorkspaceDomain};
use penumbra_store::{OsCoreStore, StoreConfig, StoreHandle};
use std::sync::Arc;

fn hlc(phys: u64, logical: u32, node: u32) -> HlcTimestamp {
    HlcTimestamp {
        physical_ms: phys,
        logical,
        node_id: node,
    }
}

fn spawn_primary() -> StoreHandle<WorkspaceDomain> {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "edge",
        penumbra_hal::env::system(),
    ));
    OsCoreStore::<WorkspaceDomain>::spawn_with_config(auth, 1, 64, StoreConfig::default()).0
}

fn spawn_replica() -> StoreHandle<WorkspaceDomain> {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "cloud",
        penumbra_hal::env::system(),
    ));
    OsCoreStore::<WorkspaceDomain>::spawn_with_config(
        auth,
        2,
        64,
        StoreConfig {
            role: StoreRole::Replica,
            ..StoreConfig::default()
        },
    )
    .0
}

async fn apply_backlog(
    primary: &StoreHandle<WorkspaceDomain>,
    replica: &StoreHandle<WorkspaceDomain>,
) -> usize {
    let backlog = primary.replication_backlog_since(Revision(0));
    let mut applied = 0;
    for delta in backlog {
        let out = replica
            .apply_replication((*delta).clone())
            .await
            .expect("apply backlog");
        assert!(matches!(out, ReplicaApply::Applied { .. }), "{out:?}");
        applied += 1;
    }
    applied
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn backlog_catchup_without_snapshot() {
    let primary = spawn_primary();
    let replica = spawn_replica();

    // 購読者なしで 3 件変更してもバックログに載る
    primary
        .dispatch_human(
            "alice",
            WorkspaceAction::AddTask {
                id: "T-9".into(),
                title: "a".into(),
                priority: 1,
            },
        )
        .await
        .expect("add");
    primary
        .dispatch_human(
            "alice",
            WorkspaceAction::AddTask {
                id: "T-8".into(),
                title: "b".into(),
                priority: 2,
            },
        )
        .await
        .expect("add");
    primary
        .dispatch_human(
            "alice",
            WorkspaceAction::SetReleaseNote { note: "n".into() },
        )
        .await
        .expect("note");

    let applied = apply_backlog(&primary, &replica).await;
    assert_eq!(applied, 3);
    assert_eq!(primary.snapshot().revision, replica.snapshot().revision);

    // 同期後は両者の Merkle 索引に差がない
    let a = primary.merkle_index();
    let b = replica.merkle_index();
    assert_eq!(a.root(), b.root());
    assert_eq!(a.diff(&b).changed.len() + a.diff(&b).removed.len(), 0);

    // 追加分だけを後から取り出せる（増分追いつき）
    let after = replica.snapshot().revision;
    primary
        .dispatch_human(
            "alice",
            WorkspaceAction::AddTask {
                id: "T-7".into(),
                title: "c".into(),
                priority: 1,
            },
        )
        .await
        .expect("add");
    let inc = primary.replication_backlog_since(after);
    assert_eq!(inc.len(), 1);
    let out = replica
        .apply_replication((*inc[0]).clone())
        .await
        .expect("apply");
    assert!(matches!(out, ReplicaApply::Applied { .. }));
    assert_eq!(primary.snapshot().revision, replica.snapshot().revision);
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn merkle_diff_localizes_divergence() {
    let primary = spawn_primary();
    let replica = spawn_replica();

    primary
        .dispatch_human(
            "alice",
            WorkspaceAction::AddTask {
                id: "T-9".into(),
                title: "a".into(),
                priority: 1,
            },
        )
        .await
        .expect("add");
    apply_backlog(&primary, &replica).await;

    // レプリカが 1 件取りこぼした（改ざんではなく取りこぼしを模倣した分岐）
    primary
        .dispatch_human(
            "alice",
            WorkspaceAction::AddTask {
                id: "T-8".into(),
                title: "b".into(),
                priority: 1,
            },
        )
        .await
        .expect("add");

    let p = primary.merkle_index();
    let r = replica.merkle_index();
    let diff = r.diff(&p);
    assert!(!diff.is_empty(), "primary is ahead");
    assert_eq!(diff.changed.len(), 1);

    // 変更された葉の包含証明はプライマリのルートに対して検証できる
    let leaf = &diff.changed[0];
    let proof = p.proof(&leaf.key).expect("leaf in primary");
    assert!(proof.verify(&p.root()));
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn merge_remote_superseded_by_newer_local() {
    let primary = spawn_primary();

    // 共通祖先 = revision 0。その後ローカルがタスク T-9 を追加
    primary
        .dispatch_human(
            "alice",
            WorkspaceAction::AddTask {
                id: "T-9".into(),
                title: "local".into(),
                priority: 1,
            },
        )
        .await
        .expect("local add");

    // クラウドは接続切れの間に同じリソースを古い HLC で書こうとしていた
    let remote = vec![StampedAction {
        hlc: hlc(1, 0, 2),
        origin: Origin::Human {
            user_id: "cloud-agent".into(),
        },
        action: WorkspaceAction::AddTask {
            id: "T-9".into(),
            title: "remote".into(),
            priority: 3,
        },
    }];
    let report = primary
        .merge_remote_actions(remote, Revision(0))
        .await
        .expect("merge");

    assert_eq!(report.applied.len(), 0, "superseded by local");
    assert_eq!(report.superseded.len(), 1);
    assert_eq!(report.superseded[0].resource, "/workspace/tasks/T-9");
    assert_eq!(report.escalated.len(), 0);
    // Main はローカルの書き込みのまま
    let snap = primary.snapshot();
    let task = snap.main_state.tasks.get("T-9").expect("task");
    assert_eq!(task.title, "local");
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn merge_remote_admits_disjoint_and_newer_actions() {
    let primary = spawn_primary();

    let remote = vec![
        StampedAction {
            hlc: hlc(10, 0, 2),
            origin: Origin::Human {
                user_id: "cloud-agent".into(),
            },
            // ローカルに無いリソース → 問題なく適用される
            action: WorkspaceAction::AddTask {
                id: "T-5".into(),
                title: "remote new".into(),
                priority: 2,
            },
        },
        StampedAction {
            hlc: hlc(11, 0, 2),
            origin: Origin::Human {
                user_id: "cloud-agent".into(),
            },
            action: WorkspaceAction::SetReleaseNote {
                note: "from cloud".into(),
            },
        },
    ];
    let report = primary
        .merge_remote_actions(remote, Revision(0))
        .await
        .expect("merge");
    assert_eq!(report.applied.len(), 2);
    for out in &report.applied {
        assert!(out.is_ok(), "{out:?}");
    }
    let snap = primary.snapshot();
    assert_eq!(
        snap.main_state.tasks.get("T-5").expect("task").title,
        "remote new"
    );
    assert_eq!(snap.main_state.release_note, "from cloud");
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn merge_remote_escalates_irreversible() {
    let primary = spawn_primary();

    let remote = vec![StampedAction {
        hlc: hlc(10, 0, 2),
        origin: Origin::Human {
            user_id: "cloud-agent".into(),
        },
        action: WorkspaceAction::PublishRelease {
            version: "1.0.0".into(),
            target_endpoint: "https://example.invalid".into(),
        },
    }];
    let report = primary
        .merge_remote_actions(remote, Revision(0))
        .await
        .expect("merge");

    // Irreversible は人間の承認へ：Main は変わらない
    assert_eq!(report.applied.len(), 0);
    assert_eq!(report.superseded.len(), 0);
    assert_eq!(report.escalated.len(), 1);
    assert_eq!(primary.snapshot().revision, Revision(0));
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn merge_remote_gap_when_base_outside_backlog() {
    let primary = spawn_primary();

    // base_revision が未来 → ギャップ
    let err = primary
        .merge_remote_actions(Vec::new(), Revision(99))
        .await
        .expect_err("future base");
    assert!(
        matches!(
            err,
            penumbra_core::runtime_model::StoreError::ReplicationGap { .. }
        ),
        "{err:?}"
    );
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn merge_remote_rejected_on_replica() {
    let replica = spawn_replica();
    let err = replica
        .merge_remote_actions(Vec::new(), Revision(0))
        .await
        .expect_err("replica");
    assert!(
        matches!(
            err,
            penumbra_core::runtime_model::StoreError::ReadOnlyReplica
        ),
        "{err:?}"
    );
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn merkle_index_reflects_state_changes() {
    let primary = spawn_primary();
    let before = primary.merkle_index();
    primary
        .dispatch_human(
            "alice",
            WorkspaceAction::AddTask {
                id: "T-9".into(),
                title: "x".into(),
                priority: 1,
            },
        )
        .await
        .expect("add");
    let after = primary.merkle_index();
    assert_ne!(before.root(), after.root());
    let diff = before.diff(&after);
    assert!(!diff.is_empty());
}
