//! `OsCoreStore<VfsDomain>` 上のコミット履歴（`feat/vfs-history`、ADR-0081）の統合テスト。
//! 承認でのコミット封印・人間の直接編集の溜め込みと明示コミット・追記型の巻き戻し・
//! 複製ログによるレプリカの履歴再現を検証する。tokio ランタイムを使うため Miri 非対象。

use penumbra_capability::attestation::DeviceRegistry;
use penumbra_capability::{
    ACTION_APPROVE_BRANCH, CapabilityAuthority, CapabilityManifest, CapabilityToken,
    SideEffectLevel,
};
use penumbra_core::approval::{ApproverKind, PolicyEvaluationRecord, PolicyVerdict};
use penumbra_core::core_types::Revision;
use penumbra_core::history::CommitOrigin;
use penumbra_core::replication::{MainChange, ReplicaApply, StoreRole};
use penumbra_core::runtime_model::StoreEvent;
use penumbra_core::runtime_model::{DispatchOutcome, StoreError};
use penumbra_hal::signer::SoftwareSigner;
use penumbra_hal::storage::HostDirectoryStorage;
use penumbra_store::{OsCoreStore, StoreConfig, StoreHandle};
use penumbra_vfs::{VfsAction, VfsContext, VfsDomain, content_hash};
use std::sync::Arc;
use std::time::Duration;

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

#[tokio::test]
#[cfg_attr(miri, ignore = "requires the tokio runtime and P-256 arithmetic")]
async fn supervisor_agent_and_human_attested_approvals_record_typed_provenance_and_replicate() {
    let alice = SoftwareSigner::generate().expect("signer");
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let mut devices = DeviceRegistry::new();
    let alice_device_id = devices
        .register_signer("alice", &alice)
        .expect("register alice");

    let storage = HostDirectoryStorage::new(std::env::temp_dir()).expect("grant temp dir");
    let (primary, _) = OsCoreStore::<VfsDomain>::spawn_with_context(
        auth.clone(),
        1,
        64,
        StoreConfig {
            role: StoreRole::Primary,
            approval_devices: devices,
            ..StoreConfig::default()
        },
        VfsContext::with_storage(Arc::new(storage)),
    );
    let (replica, _) = OsCoreStore::<VfsDomain>::spawn_with_config(
        auth.clone(),
        2,
        64,
        StoreConfig {
            role: StoreRole::Replica,
            ..StoreConfig::default()
        },
    );
    let mut log = primary.subscribe_replication();

    let worker_token = auth.approve_manifest(&CapabilityManifest {
        task_name: "vfs worker".to_string(),
        justification: "write vfs".to_string(),
        requested_subject: "vfs-worker".to_string(),
        requested_actions: ["*"].into_iter().map(String::from).collect(),
        resource_prefix: "/vfs".to_string(),
        max_side_effect: SideEffectLevel::Irreversible,
        ttl_ms: 60_000,
        max_effect_budget: 20,
    });
    let supervisor_token = auth.approve_manifest(&CapabilityManifest {
        task_name: "vfs supervisor".to_string(),
        justification: "approve reversible vfs edits".to_string(),
        requested_subject: "vfs-supervisor".to_string(),
        requested_actions: [ACTION_APPROVE_BRANCH.to_string()].into_iter().collect(),
        resource_prefix: "/vfs".to_string(),
        max_side_effect: SideEffectLevel::Reversible,
        ttl_ms: 60_000,
        max_effect_budget: 10,
    });

    // 1. Human device-signed irreversible VFS commit records device_id & signature_digest.
    //    An approval seals a commit only when the tree changed (ADR-0082), so the branch writes a
    //    file and then commits it to a mounted directory: the write changes the tree.
    let dir = std::env::temp_dir().join(format!(
        "penumbra_vfs_approval_proof_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&dir).expect("create mount dir");
    let mut events = primary.subscribe_events();
    let DispatchOutcome::CommittedToMain {
        dispatched_effect: Some(load_id),
        ..
    } = primary
        .dispatch_human(
            "alice",
            VfsAction::Mount {
                root: dir.to_string_lossy().into_owned(),
            },
        )
        .await
        .expect("human mount")
    else {
        panic!("a human mount dispatches a load effect");
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match events.recv().await {
                Ok(StoreEvent::EffectCompleted { effect_id, .. }) if effect_id == load_id => {
                    break;
                }
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => panic!("events closed"),
            }
        }
    })
    .await
    .expect("the mount completes");

    let staged = primary
        .dispatch_agent(
            "vfs-worker",
            worker_token.clone(),
            None,
            write("to-disk.txt", "staged", None),
        )
        .await
        .expect("worker write");
    let irrev_out = primary
        .dispatch_agent(
            "vfs-worker",
            worker_token.clone(),
            Some(branch_of(&staged)),
            VfsAction::CommitToDisk {},
        )
        .await
        .expect("commit to disk request");
    let irrev_branch = branch_of(&irrev_out);
    let DispatchOutcome::Approved {
        dispatched_effect: Some(flush_id),
        ..
    } = primary
        .approve_branch_with_signer("alice", irrev_branch, None, &alice)
        .await
        .expect("human attested commit to disk")
    else {
        panic!("the approval dispatches the disk write");
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match events.recv().await {
                Ok(StoreEvent::EffectCompleted { effect_id, .. }) if effect_id == flush_id => {
                    break;
                }
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => panic!("events closed"),
            }
        }
    })
    .await
    .expect("the disk write completes");
    assert_eq!(
        std::fs::read_to_string(dir.join("to-disk.txt")).expect("written to disk"),
        "staged"
    );
    let _ = std::fs::remove_dir_all(&dir);

    let snap_human = primary.snapshot();
    let head_human = snap_human.main_state.history.head_commit().expect("head1");
    assert_eq!(head_human.approver.as_deref(), Some("alice"));
    assert_eq!(head_human.provenance.approvals.len(), 1);
    let human_rec = &head_human.provenance.approvals[0];
    assert_eq!(human_rec.approver_kind, ApproverKind::Human);
    assert_eq!(human_rec.approver_id, "alice");
    assert_eq!(
        human_rec.device_id.as_deref(),
        Some(alice_device_id.to_string().as_str())
    );
    assert_eq!(
        human_rec.signature_digest,
        head_human.provenance.approval_signature_digest
    );
    assert!(human_rec.signature_digest.is_some());

    // 2. Supervisor agent approves a reversible VFS branch.
    let out = primary
        .dispatch_agent(
            "vfs-worker",
            worker_token.clone(),
            None,
            write("sup.txt", "by worker", None),
        )
        .await
        .expect("worker write");
    let rev_branch = branch_of(&out);
    let digest = primary
        .snapshot()
        .shadow_branches
        .get(&rev_branch)
        .expect("branch")
        .evaluation_digest()
        .expect("eval digest");
    let eval = PolicyEvaluationRecord {
        policy_id: "vfs-review".to_string(),
        policy_version: "1.0.0".to_string(),
        inputs_digest: digest,
        verdict: PolicyVerdict::Approve,
        rationale: "safe text file".to_string(),
    };

    primary
        .approve_branch_as_agent(
            "vfs-supervisor",
            supervisor_token.clone(),
            rev_branch,
            None,
            eval.clone(),
        )
        .await
        .expect("supervisor approval");

    let snap = primary.snapshot();
    let head = snap.main_state.history.head_commit().expect("head2");
    assert_eq!(head.approver.as_deref(), Some("agent:vfs-supervisor"));
    assert_eq!(head.provenance.approvals.len(), 1);
    let rec = &head.provenance.approvals[0];
    assert_eq!(rec.approver_kind, ApproverKind::Agent);
    assert_eq!(rec.approver_id, "vfs-supervisor");
    assert_eq!(rec.approver_token_id, Some(supervisor_token.id));
    assert_eq!(
        rec.approver_scope_digest,
        Some(supervisor_token.scope_digest())
    );
    assert_eq!(rec.policy_evaluation.as_ref(), Some(&eval));
    assert!(!rec.escalated);

    // Ensure token secrets never appear in serialized state or vfs.list_commits.
    let state_json = serde_json::to_string(&snap.main_state).expect("serialize state");
    assert!(!state_json.contains(&worker_token.signature));
    assert!(!state_json.contains(&supervisor_token.signature));
    let listed = primary
        .dispatch_human("alice", VfsAction::ListCommits {})
        .await
        .expect("list commits");
    if let DispatchOutcome::ReadOnly { value, .. } = listed {
        let rendered = value.to_string();
        assert!(rendered.contains("vfs-supervisor"));
        assert!(!rendered.contains(&supervisor_token.signature));
    } else {
        panic!("expected ReadOnly from ListCommits");
    }

    // 3. Replica replays the log and matches primary history & Merkle root.
    while let Ok(delta) = log.try_recv() {
        let applied = replica
            .apply_replication((*delta).clone())
            .await
            .expect("replica applies");
        assert!(matches!(applied, ReplicaApply::Applied { .. }));
    }
    assert_eq!(
        replica.snapshot().main_state.history,
        primary.snapshot().main_state.history
    );
    assert_eq!(primary.merkle_index().root(), replica.merkle_index().root());

    primary.shutdown().await;
    replica.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
async fn an_agent_then_human_approval_records_both_approvals_in_order() {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let (store, _) = OsCoreStore::<VfsDomain>::spawn_with_config(
        auth.clone(),
        1,
        64,
        StoreConfig {
            // Every branch with any risk needs the supervisor and then a human.
            acceptance_policy: penumbra_core::approval::AcceptancePolicy {
                agent_only_max_risk: 0,
                ..penumbra_core::approval::AcceptancePolicy::default()
            },
            ..StoreConfig::default()
        },
    );
    let worker = auth.approve_manifest(&CapabilityManifest {
        task_name: "vfs worker".to_string(),
        justification: "write vfs".to_string(),
        requested_subject: "vfs-worker".to_string(),
        requested_actions: ["*"].into_iter().map(String::from).collect(),
        resource_prefix: "/vfs".to_string(),
        max_side_effect: SideEffectLevel::Reversible,
        ttl_ms: 60_000,
        max_effect_budget: 20,
    });
    let supervisor = auth.approve_manifest(&CapabilityManifest {
        task_name: "vfs supervisor".to_string(),
        justification: "review vfs edits".to_string(),
        requested_subject: "vfs-supervisor".to_string(),
        requested_actions: [ACTION_APPROVE_BRANCH.to_string()].into_iter().collect(),
        resource_prefix: "/vfs".to_string(),
        max_side_effect: SideEffectLevel::Reversible,
        ttl_ms: 60_000,
        max_effect_budget: 10,
    });

    let out = store
        .dispatch_agent("vfs-worker", worker, None, write("pair.txt", "x", None))
        .await
        .expect("worker write");
    let branch = branch_of(&out);
    let eval = PolicyEvaluationRecord {
        policy_id: "vfs-review".to_string(),
        policy_version: "1.0.0".to_string(),
        inputs_digest: store
            .snapshot()
            .shadow_branches
            .get(&branch)
            .expect("branch")
            .evaluation_digest()
            .expect("digest"),
        verdict: PolicyVerdict::Approve,
        rationale: "safe text file".to_string(),
    };

    let first = store
        .approve_branch_as_agent("vfs-supervisor", supervisor.clone(), branch, None, eval)
        .await
        .expect("supervisor approval");
    assert!(matches!(first, DispatchOutcome::ApprovalRecorded { .. }));
    assert!(store.snapshot().main_state.history.is_empty());

    store
        .approve_branch("alice", branch, None)
        .await
        .expect("human approval");
    let snap = store.snapshot();
    let head = snap.main_state.history.head_commit().expect("head");
    assert_eq!(head.approver.as_deref(), Some("alice"));
    let approvals = &head.provenance.approvals;
    assert_eq!(approvals.len(), 2);
    assert_eq!(approvals[0].approver_kind, ApproverKind::Agent);
    assert_eq!(approvals[0].approver_token_id, Some(supervisor.id));
    assert_eq!(approvals[1].approver_kind, ApproverKind::Human);
    assert_eq!(approvals[1].approver_id, "alice");
}
