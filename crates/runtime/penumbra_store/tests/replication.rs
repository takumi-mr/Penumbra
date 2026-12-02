//! エッジ主導の Main 複製（ADR-0044）。プライマリの複製ログをレプリカへ適用し、
//! 同じ Main が再現されること、および不正なログが拒否されることを確かめる。
//! tokio ランタイムを使うため Miri 非対象。

use penumbra_capability::attestation::DeviceRegistry;
use penumbra_capability::{
    CapabilityAuthority, CapabilityManifest, CapabilityToken, SideEffectLevel,
};
use penumbra_core::core_types::Revision;
use penumbra_core::replication::{MainChange, ReplicaApply, ReplicationDelta, StoreRole};
use penumbra_core::runtime_model::{DispatchOutcome, StoreError, StoreEvent};
use penumbra_demo::{WorkspaceAction, WorkspaceDomain};
use penumbra_hal::signer::SoftwareSigner;
use penumbra_store::{OsCoreStore, StoreConfig, StoreHandle};
use std::sync::Arc;
use tokio::sync::broadcast::Receiver;
use tokio::time::{Duration, timeout};

type Delta = ReplicationDelta<WorkspaceDomain>;

struct Pair {
    primary: StoreHandle<WorkspaceDomain>,
    replica: StoreHandle<WorkspaceDomain>,
    log: Receiver<Arc<Delta>>,
    token: CapabilityToken,
    signer: SoftwareSigner,
}

impl Pair {
    fn boot() -> Self {
        let auth = Arc::new(CapabilityAuthority::new_ephemeral(
            "edge",
            penumbra_hal::env::system(),
        ));
        let signer = SoftwareSigner::generate().expect("signer");
        let mut approval_devices = DeviceRegistry::new();
        approval_devices
            .register_signer("alice", &signer)
            .expect("register");
        let (primary, _) = OsCoreStore::<WorkspaceDomain>::spawn_with_config(
            auth.clone(),
            1,
            64,
            StoreConfig {
                approval_devices,
                ..StoreConfig::default()
            },
        );
        let replica = spawn_replica();
        let log = primary.subscribe_replication();
        let token = auth.approve_manifest(&CapabilityManifest {
            task_name: "replication test".to_string(),
            justification: "agent actions on the primary".to_string(),
            requested_subject: "agent".to_string(),
            requested_actions: ["workspace.add_task", "workspace.publish_release"]
                .into_iter()
                .map(String::from)
                .collect(),
            resource_prefix: "/workspace".to_string(),
            max_side_effect: SideEffectLevel::Irreversible,
            ttl_ms: 60_000,
            max_effect_budget: 20,
        });
        Self {
            primary,
            replica,
            log,
            token,
            signer,
        }
    }

    async fn human(&self, action: WorkspaceAction) {
        self.primary
            .dispatch_human("alice", action)
            .await
            .expect("human action");
    }

    /// 溜まっている複製ログをすべてレプリカへ適用し、件数を返す。
    async fn sync(&mut self) -> usize {
        let mut applied = 0;
        while let Ok(delta) = self.log.try_recv() {
            let outcome = self
                .replica
                .apply_replication((*delta).clone())
                .await
                .expect("apply replication");
            assert!(
                matches!(outcome, ReplicaApply::Applied { .. }),
                "{outcome:?}"
            );
            applied += 1;
        }
        applied
    }

    fn assert_converged(&self) {
        assert_converged(&self.primary, &self.replica);
    }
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

fn assert_converged(
    primary: &StoreHandle<WorkspaceDomain>,
    replica: &StoreHandle<WorkspaceDomain>,
) {
    let (p, r) = (primary.snapshot(), replica.snapshot());
    assert_eq!(p.revision, r.revision, "revision");
    assert_eq!(
        serde_json::to_value(&p.main_state).expect("primary state"),
        serde_json::to_value(&r.main_state).expect("replica state"),
        "Main state"
    );
}

fn add_task(id: &str) -> WorkspaceAction {
    WorkspaceAction::AddTask {
        id: id.to_string(),
        title: format!("task {id}"),
        priority: 1,
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn human_actions_replicate_in_order() {
    let mut pair = Pair::boot();
    for id in ["T-1", "T-2", "T-3"] {
        pair.human(add_task(id)).await;
    }
    pair.human(WorkspaceAction::ToggleTask {
        id: "T-2".to_string(),
        completed: true,
    })
    .await;

    assert_eq!(pair.sync().await, 4);
    pair.assert_converged();
    assert_eq!(pair.replica.snapshot().revision, Revision(4));
    assert!(pair.replica.snapshot().main_state.tasks["T-2"].completed);
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn approved_branches_replicate_as_their_action_log() {
    let mut pair = Pair::boot();
    pair.human(add_task("T-0")).await;
    let DispatchOutcome::IsolatedInShadow { branch_id, .. } = pair
        .primary
        .dispatch_agent("agent", pair.token.clone(), None, add_task("AI-1"))
        .await
        .expect("agent action")
    else {
        panic!("reversible agent action must be isolated");
    };
    pair.primary
        .dispatch_agent(
            "agent",
            pair.token.clone(),
            Some(branch_id),
            add_task("AI-2"),
        )
        .await
        .expect("second agent action");
    pair.primary
        .approve_branch("alice", branch_id, None)
        .await
        .expect("approve");

    // ブランチ内の操作は Main を変えないので、ログは人間の 1 件とマージの 1 件
    let deltas: Vec<Arc<Delta>> = std::iter::from_fn(|| pair.log.try_recv().ok()).collect();
    assert_eq!(deltas.len(), 2);
    match &deltas[1].change {
        MainChange::BranchMerged {
            branch_id: merged,
            approver,
            actions,
        } => {
            assert_eq!(*merged, branch_id);
            assert_eq!(approver, "alice");
            assert_eq!(actions.len(), 2);
        }
        other => panic!("expected BranchMerged, got {other:?}"),
    }
    for delta in deltas {
        pair.replica
            .apply_replication((*delta).clone())
            .await
            .expect("apply");
    }
    pair.assert_converged();
    assert!(
        pair.replica
            .snapshot()
            .main_state
            .tasks
            .contains_key("AI-2")
    );
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime and P-256 arithmetic")]
async fn irreversible_effects_run_only_on_the_primary_and_their_results_replicate() {
    let mut pair = Pair::boot();
    let mut events = pair.primary.subscribe_events();
    pair.human(add_task("T-1")).await;
    pair.human(WorkspaceAction::ToggleTask {
        id: "T-1".to_string(),
        completed: true,
    })
    .await;
    pair.human(WorkspaceAction::SetReleaseNote {
        note: "ready".to_string(),
    })
    .await;
    let DispatchOutcome::AwaitingApproval { branch_id, .. } = pair
        .primary
        .dispatch_agent(
            "agent",
            pair.token.clone(),
            None,
            WorkspaceAction::PublishRelease {
                version: "1.0.0".to_string(),
                target_endpoint: "https://release.penumbra.local".to_string(),
            },
        )
        .await
        .expect("publish request")
    else {
        panic!("publish must await approval");
    };
    pair.primary
        .approve_branch_with_signer("alice", branch_id, None, &pair.signer)
        .await
        .expect("signed approval");
    timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(StoreEvent::EffectCompleted { .. }) = events.recv().await {
                break;
            }
        }
    })
    .await
    .expect("effect completes on the primary");

    // 人間 3 件 + マージ 1 件 + Effect 結果 1 件
    assert_eq!(pair.sync().await, 5);
    pair.assert_converged();
    // レプリカは Effect を実行しない：公開は 1 回だけ
    assert_eq!(
        pair.replica.snapshot().main_state.published_releases.len(),
        1
    );
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn replica_refuses_local_changes() {
    let pair = Pair::boot();
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "cloud",
        penumbra_hal::env::system(),
    ));
    let token = auth.approve_manifest(&CapabilityManifest {
        task_name: "cloud agent".to_string(),
        justification: "must not write to a replica".to_string(),
        requested_subject: "agent".to_string(),
        requested_actions: ["workspace.add_task"]
            .into_iter()
            .map(String::from)
            .collect(),
        resource_prefix: "/workspace".to_string(),
        max_side_effect: SideEffectLevel::Reversible,
        ttl_ms: 60_000,
        max_effect_budget: 5,
    });

    assert!(matches!(
        pair.replica.dispatch_human("mallory", add_task("X")).await,
        Err(StoreError::ReadOnlyReplica)
    ));
    assert!(matches!(
        pair.replica
            .dispatch_agent("agent", token, None, add_task("X"))
            .await,
        Err(StoreError::ReadOnlyReplica)
    ));
    let missing = penumbra_core::runtime_model::BranchId::random(&penumbra_hal::env::OsEntropy);
    assert!(matches!(
        pair.replica.approve_branch("mallory", missing, None).await,
        Err(StoreError::ReadOnlyReplica)
    ));
    assert!(matches!(
        pair.replica.reject_branch("mallory", missing).await,
        Err(StoreError::ReadOnlyReplica)
    ));
    assert_eq!(pair.replica.snapshot().revision, Revision(0));

    // プライマリは複製ログを受け付けない
    let snapshot = pair.primary.replication_snapshot();
    assert!(matches!(
        pair.primary.reset_replica(snapshot).await,
        Err(StoreError::NotAReplica)
    ));
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn gaps_are_rejected_and_duplicates_ignored() {
    let mut pair = Pair::boot();
    pair.human(add_task("T-1")).await;
    pair.human(add_task("T-2")).await;
    let first = pair.log.try_recv().expect("delta 1");
    let second = pair.log.try_recv().expect("delta 2");

    // 1 件目を飛ばして 2 件目を適用 → 欠落
    let err = pair
        .replica
        .apply_replication((*second).clone())
        .await
        .expect_err("gap");
    assert!(matches!(
        err,
        StoreError::ReplicationGap {
            expected: Revision(0),
            received: Revision(1)
        }
    ));

    pair.replica
        .apply_replication((*first).clone())
        .await
        .expect("apply 1");
    // 同じエントリの再送は無視
    assert_eq!(
        pair.replica
            .apply_replication((*first).clone())
            .await
            .expect("duplicate"),
        ReplicaApply::AlreadyApplied {
            revision: Revision(1)
        }
    );
    pair.replica
        .apply_replication((*second).clone())
        .await
        .expect("apply 2");
    pair.assert_converged();
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn tampered_delta_is_detected_and_not_applied() {
    let mut pair = Pair::boot();
    pair.human(add_task("T-1")).await;
    let genuine = pair.log.try_recv().expect("delta");

    // 内容をすり替え、ダイジェストはそのまま
    let mut forged = (*genuine).clone();
    forged.change = MainChange::Action {
        origin: "alice".to_string(),
        action: add_task("EVIL"),
    };
    let err = pair
        .replica
        .apply_replication(forged)
        .await
        .expect_err("diverged");
    assert!(matches!(
        err,
        StoreError::ReplicationDiverged {
            revision: Revision(1)
        }
    ));
    assert_eq!(pair.replica.snapshot().revision, Revision(0));
    assert!(
        !pair
            .replica
            .snapshot()
            .main_state
            .tasks
            .contains_key("EVIL")
    );

    // 本物は適用できる
    pair.replica
        .apply_replication((*genuine).clone())
        .await
        .expect("genuine");
    pair.assert_converged();
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn late_replica_catches_up_from_a_snapshot_then_the_log() {
    let pair = Pair::boot();
    for id in ["T-1", "T-2", "T-3"] {
        pair.human(add_task(id)).await;
    }

    // 途中参加：先に購読し、次にスナップショット（購読とスナップショットの間の変更を取りこぼさない）
    let late = spawn_replica();
    let mut log = pair.primary.subscribe_replication();
    pair.human(add_task("T-4")).await;
    let snapshot = pair.primary.replication_snapshot();
    pair.human(add_task("T-5")).await;

    late.reset_replica(snapshot)
        .await
        .expect("reset from snapshot");
    let mut outcomes = Vec::new();
    while let Ok(delta) = log.try_recv() {
        outcomes.push(
            late.apply_replication((*delta).clone())
                .await
                .expect("apply"),
        );
    }
    // T-4 はスナップショットに含まれるので無視され、T-5 だけが適用される
    assert_eq!(
        outcomes,
        vec![
            ReplicaApply::AlreadyApplied {
                revision: Revision(4)
            },
            ReplicaApply::Applied {
                revision: Revision(5)
            },
        ]
    );
    assert_converged(&pair.primary, &late);

    // ダイジェストの合わないスナップショットは拒否
    let mut corrupt = pair.primary.replication_snapshot();
    corrupt.state_digest = [0; 32];
    assert!(matches!(
        spawn_replica().reset_replica(corrupt).await,
        Err(StoreError::ReplicationDiverged { .. })
    ));
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn replica_clock_follows_the_primary() {
    let mut pair = Pair::boot();
    pair.human(add_task("T-1")).await;
    let delta_hlc = {
        let delta = pair.log.try_recv().expect("delta");
        let hlc = delta.hlc;
        pair.replica
            .apply_replication((*delta).clone())
            .await
            .expect("apply");
        hlc
    };
    let replica_hlc = pair.replica.snapshot().hlc;
    assert_eq!(replica_hlc.node_id, 2, "replica keeps its own node id");
    assert!(
        (replica_hlc.physical_ms, replica_hlc.logical) > (delta_hlc.physical_ms, delta_hlc.logical),
        "replica HLC must move past the primary's: {replica_hlc:?} vs {delta_hlc:?}"
    );
    assert_eq!(pair.sync().await, 0);
}

/// 履歴を持たないドメインは履歴操作を拒否し、承認でもリビジョンを余計に進めない（ADR-0081）。
#[tokio::test]
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
async fn domains_without_history_reject_history_operations() {
    let pair = Pair::boot();
    let before = pair.primary.snapshot().revision;
    let err = pair
        .primary
        .commit_history("alice", None)
        .await
        .expect_err("no history in this domain");
    assert!(matches!(err, StoreError::HistoryError(_)), "{err:?}");
    let err = pair
        .primary
        .restore_history("alice", "ab".repeat(32), None)
        .await
        .expect_err("no history in this domain");
    assert!(matches!(err, StoreError::HistoryError(_)), "{err:?}");
    assert_eq!(pair.primary.snapshot().revision, before, "nothing changed");
}
