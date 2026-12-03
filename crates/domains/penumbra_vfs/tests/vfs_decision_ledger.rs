//! Every approval and rejection lands in the VFS decision ledger, whether or not it sealed a
//! commit (`feat/approval-ledger`, ADR-0089). tokio ランタイムと P-256 演算を使うため Miri 非対象。

use penumbra_capability::attestation::DeviceRegistry;
use penumbra_capability::{
    ACTION_APPROVE_BRANCH, CapabilityAuthority, CapabilityManifest, CapabilityToken,
    SideEffectLevel,
};
use penumbra_core::approval::{
    AcceptancePolicy, ApproverKind, PolicyEvaluationRecord, PolicyVerdict,
};
use penumbra_core::ledger::{BranchDecision, LedgerRecord};
use penumbra_core::replication::{MainChange, ReplicaApply, StoreRole};
use penumbra_core::runtime_model::{BranchId, DispatchOutcome, StoreError};
use penumbra_hal::signer::SoftwareSigner;
use penumbra_store::{OsCoreStore, StoreConfig, StoreHandle};
use penumbra_vfs::{VfsAction, VfsDomain};
use std::sync::Arc;

const WORKER: &str = "vfs-worker";
const SUPERVISOR: &str = "vfs-supervisor";

struct Node {
    auth: Arc<CapabilityAuthority>,
    store: StoreHandle<VfsDomain>,
    worker: CapabilityToken,
    alice: SoftwareSigner,
}

fn boot(acceptance_policy: AcceptancePolicy) -> Node {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let alice = SoftwareSigner::generate().expect("signer");
    let mut devices = DeviceRegistry::new();
    devices.register_signer("alice", &alice).expect("register");
    let (store, _) = OsCoreStore::<VfsDomain>::spawn_with_config(
        auth.clone(),
        1,
        64,
        StoreConfig {
            approval_devices: devices,
            acceptance_policy,
            ..StoreConfig::default()
        },
    );
    let worker = auth.approve_manifest(&CapabilityManifest {
        task_name: "vfs worker".to_string(),
        justification: "write vfs".to_string(),
        requested_subject: WORKER.to_string(),
        requested_actions: ["*"].into_iter().map(String::from).collect(),
        resource_prefix: "/vfs".to_string(),
        max_side_effect: SideEffectLevel::Irreversible,
        ttl_ms: 60_000,
        max_effect_budget: 20,
    });
    Node {
        auth,
        store,
        worker,
        alice,
    }
}

impl Node {
    async fn stage(&self, action: VfsAction) -> BranchId {
        match self
            .store
            .dispatch_agent(WORKER, self.worker.clone(), None, action)
            .await
            .expect("stage")
        {
            DispatchOutcome::IsolatedInShadow { branch_id, .. }
            | DispatchOutcome::AwaitingApproval { branch_id, .. } => branch_id,
            other => panic!("expected a shadow branch, got {other:?}"),
        }
    }

    fn digest_of(&self, branch: BranchId) -> [u8; 32] {
        self.store
            .snapshot()
            .shadow_branches
            .get(&branch)
            .expect("branch")
            .evaluation_digest()
            .expect("digest")
    }

    fn ledger(&self) -> Vec<LedgerRecord> {
        let snap = self.store.snapshot();
        assert_eq!(snap.main_state.ledger.verify(), Ok(()));
        snap.main_state.ledger.iter().cloned().collect()
    }
}

fn write(path: &str, content: &str) -> VfsAction {
    VfsAction::WriteFile {
        path: path.to_string(),
        content: content.to_string(),
        base_hash: None,
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
async fn an_approval_that_seals_a_commit_points_to_it() {
    let n = boot(AcceptancePolicy::default());
    let branch = n.stage(write("a.txt", "one")).await;
    let digest = n.digest_of(branch);
    n.store
        .approve_branch("alice", branch, None)
        .await
        .expect("approve");

    let head = n
        .store
        .snapshot()
        .main_state
        .history
        .head
        .clone()
        .expect("a commit was sealed");
    let ledger = n.ledger();
    assert_eq!(ledger.len(), 1);
    let entry = &ledger[0].entry;
    assert_eq!(entry.branch_id, branch);
    assert_eq!(entry.agent_id, WORKER);
    assert_eq!(entry.branch_digest, digest);
    let BranchDecision::Approved {
        approvals,
        effect_id,
        commit,
    } = &entry.decision
    else {
        panic!("expected an approval: {entry:?}");
    };
    assert_eq!(commit.as_deref(), Some(head.as_str()));
    assert_eq!(*effect_id, None);
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0].approver_kind, ApproverKind::Human);
    assert_eq!(approvals[0].approver_id, "alice");
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires the tokio runtime and P-256 arithmetic")]
async fn an_attested_approval_that_changes_no_tree_is_still_recorded() {
    let n = boot(AcceptancePolicy::default());
    // A mount is irreversible and changes no file until it loads, so no commit is sealed.
    let branch = n
        .stage(VfsAction::Mount {
            root: std::env::temp_dir()
                .join("penumbra_ledger_mount_not_granted")
                .to_string_lossy()
                .into_owned(),
        })
        .await;
    let DispatchOutcome::Approved {
        dispatched_effect: Some(effect),
        ..
    } = n
        .store
        .approve_branch_with_signer("alice", branch, None, &n.alice)
        .await
        .expect("attested approval")
    else {
        panic!("the approval starts the mount");
    };

    assert!(
        n.store.snapshot().main_state.history.is_empty(),
        "no commit for an unchanged tree (ADR-0082)"
    );
    let ledger = n.ledger();
    assert_eq!(ledger.len(), 1);
    let BranchDecision::Approved {
        approvals,
        effect_id,
        commit,
    } = &ledger[0].entry.decision
    else {
        panic!("expected an approval");
    };
    assert_eq!(*commit, None);
    assert_eq!(*effect_id, Some(effect));
    assert!(approvals[0].device_id.is_some());
    assert!(approvals[0].signature_digest.is_some());
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
async fn a_rejection_is_recorded_and_changes_nothing_else() {
    let n = boot(AcceptancePolicy::default());
    let branch = n.stage(write("a.txt", "one")).await;
    let digest = n.digest_of(branch);
    n.store.reject_branch("bob", branch).await.expect("reject");

    let snap = n.store.snapshot();
    assert!(snap.main_state.history.is_empty());
    assert!(snap.main_state.files.is_empty());
    let ledger = n.ledger();
    assert_eq!(ledger.len(), 1);
    assert_eq!(ledger[0].entry.branch_digest, digest);
    assert_eq!(
        ledger[0].entry.decision,
        BranchDecision::Rejected {
            rejected_by: "bob".to_string()
        }
    );

    // Rejecting a branch that does not exist records nothing.
    let err = n
        .store
        .reject_branch("bob", branch)
        .await
        .expect_err("gone");
    assert!(matches!(err, StoreError::BranchNotFound(_)));
    assert_eq!(n.ledger().len(), 1);
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
async fn a_two_step_approval_is_one_entry_with_both_approvals() {
    let n = boot(AcceptancePolicy {
        agent_only_max_risk: 0,
        ..AcceptancePolicy::default()
    });
    let supervisor = n.auth.approve_manifest(&CapabilityManifest {
        task_name: "vfs supervisor".to_string(),
        justification: "review vfs edits".to_string(),
        requested_subject: SUPERVISOR.to_string(),
        requested_actions: [ACTION_APPROVE_BRANCH.to_string()].into_iter().collect(),
        resource_prefix: "/vfs".to_string(),
        max_side_effect: SideEffectLevel::Reversible,
        ttl_ms: 60_000,
        max_effect_budget: 10,
    });
    let branch = n.stage(write("a.txt", "one")).await;
    let eval = PolicyEvaluationRecord {
        policy_id: "review".to_string(),
        policy_version: "1".to_string(),
        inputs_digest: n.digest_of(branch),
        verdict: PolicyVerdict::Approve,
        rationale: "fine".to_string(),
    };
    let first = n
        .store
        .approve_branch_as_agent(SUPERVISOR, supervisor, branch, None, eval)
        .await
        .expect("agent");
    assert!(matches!(first, DispatchOutcome::ApprovalRecorded { .. }));
    assert!(n.ledger().is_empty(), "nothing is decided yet");

    n.store
        .approve_branch("alice", branch, None)
        .await
        .expect("human");
    let ledger = n.ledger();
    assert_eq!(ledger.len(), 1);
    let BranchDecision::Approved { approvals, .. } = &ledger[0].entry.decision else {
        panic!("expected an approval");
    };
    let kinds: Vec<ApproverKind> = approvals.iter().map(|a| a.approver_kind).collect();
    assert_eq!(kinds, [ApproverKind::Agent, ApproverKind::Human]);
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
async fn a_replica_replays_the_ledger_and_refuses_a_forged_one() {
    let primary = boot(AcceptancePolicy::default());
    let (replica, _) = OsCoreStore::<VfsDomain>::spawn_with_config(
        primary.auth.clone(),
        2,
        64,
        StoreConfig {
            role: StoreRole::Replica,
            ..StoreConfig::default()
        },
    );
    let mut log = primary.store.subscribe_replication();

    let kept = primary.stage(write("a.txt", "one")).await;
    primary
        .store
        .approve_branch("alice", kept, None)
        .await
        .expect("approve");
    let dropped = primary.stage(write("b.txt", "two")).await;
    primary
        .store
        .reject_branch("bob", dropped)
        .await
        .expect("reject");

    let mut decisions = 0;
    while let Ok(delta) = log.try_recv() {
        if matches!(delta.change, MainChange::Decision { .. }) {
            decisions += 1;
        }
        let applied = replica
            .apply_replication((*delta).clone())
            .await
            .expect("the replica applies the delta (digest verified)");
        assert!(matches!(applied, ReplicaApply::Applied { .. }));
    }
    assert_eq!(decisions, 2);
    assert_eq!(
        replica.snapshot().main_state.ledger,
        primary.store.snapshot().main_state.ledger
    );
    assert_eq!(
        primary.store.merkle_index().root(),
        replica.merkle_index().root()
    );

    // A snapshot whose ledger says the rejected branch was approved does not match the primary.
    let (fresh, _) = OsCoreStore::<VfsDomain>::spawn_with_config(
        primary.auth.clone(),
        3,
        64,
        StoreConfig {
            role: StoreRole::Replica,
            ..StoreConfig::default()
        },
    );
    let mut forged = primary.store.replication_snapshot();
    let json = serde_json::to_string(&forged.state.ledger).expect("serialize");
    forged.state.ledger =
        serde_json::from_str(&json.replace("\"bob\"", "\"alice\"")).expect("parse");
    let err = fresh
        .reset_replica(forged)
        .await
        .expect_err("a forged ledger is refused");
    assert!(
        matches!(err, StoreError::ReplicationDiverged { .. }),
        "{err:?}"
    );
}
