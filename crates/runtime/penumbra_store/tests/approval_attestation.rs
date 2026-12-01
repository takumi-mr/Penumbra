//! 不可逆 Effect のコミットに対する承認署名の必須化（ADR-0041）。
//! tokio ランタイムと P-256 演算を使うため Miri 非対象。

use penumbra_capability::attestation::{ApprovalSigner, DeviceRegistry};
use penumbra_capability::{
    CapabilityAuthority, CapabilityManifest, CapabilityToken, SideEffectLevel,
};
use penumbra_core::runtime_model::{BranchId, BranchStatus, DispatchOutcome, StoreError};
use penumbra_demo::{WorkspaceAction, WorkspaceDomain};
use penumbra_hal::signer::SoftwareSigner;
use penumbra_store::{OsCoreStore, StoreConfig, StoreHandle};
use std::sync::Arc;
use tokio::task::JoinHandle;

const ALICE: &str = "alice";
const BOB: &str = "bob";

struct Harness {
    store: StoreHandle<WorkspaceDomain>,
    handle: JoinHandle<()>,
    token: CapabilityToken,
}

impl Harness {
    /// `devices` の (ユーザー, 署名器) を登録したストアを起動する。
    fn boot(devices: &[(&str, &SoftwareSigner)]) -> Self {
        let auth = Arc::new(CapabilityAuthority::new_ephemeral(
            "kernel",
            penumbra_hal::env::system(),
        ));
        let mut approval_devices = DeviceRegistry::new();
        for (user, signer) in devices {
            approval_devices
                .register_signer(*user, *signer)
                .expect("register signer");
        }
        let (store, handle) = OsCoreStore::<WorkspaceDomain>::spawn_with_config(
            auth.clone(),
            1,
            64,
            StoreConfig {
                approval_devices,
                ..StoreConfig::default()
            },
        );
        let token = auth.approve_manifest(&CapabilityManifest {
            task_name: "attestation test".to_string(),
            justification: "exercise irreversible approval".to_string(),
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
            store,
            handle,
            token,
        }
    }

    async fn human(&self, action: WorkspaceAction) {
        self.store
            .dispatch_human(ALICE, action)
            .await
            .expect("human action");
    }

    /// 公開可能な状態を作り、AI に `PublishRelease`（Irreversible）を要求させる。
    async fn awaiting_publish(&self, version: &str) -> BranchId {
        self.human(WorkspaceAction::AddTask {
            id: format!("T-{version}"),
            title: "ship it".to_string(),
            priority: 1,
        })
        .await;
        self.human(WorkspaceAction::ToggleTask {
            id: format!("T-{version}"),
            completed: true,
        })
        .await;
        self.human(WorkspaceAction::SetReleaseNote {
            note: "ready".to_string(),
        })
        .await;
        match self
            .store
            .dispatch_agent(
                "agent",
                self.token.clone(),
                None,
                WorkspaceAction::PublishRelease {
                    version: version.to_string(),
                    target_endpoint: "https://release.penumbra.local".to_string(),
                },
            )
            .await
            .expect("publish request")
        {
            DispatchOutcome::AwaitingApproval {
                branch_id,
                effect_id: Some(_),
                ..
            } => branch_id,
            other => panic!("expected AwaitingApproval with an effect, got {other:?}"),
        }
    }

    fn is_awaiting(&self, branch: BranchId) -> bool {
        self.store
            .snapshot()
            .shadow_branches
            .get(&branch)
            .is_some_and(|b| b.status == BranchStatus::AwaitingApproval)
    }

    async fn shutdown(self) {
        self.store.shutdown().await;
        let _ = self.handle.await;
    }
}

fn signer() -> SoftwareSigner {
    SoftwareSigner::generate().expect("software signer")
}

fn assert_rejected(result: Result<DispatchOutcome<WorkspaceDomain>, StoreError>, needle: &str) {
    match result {
        Err(StoreError::AttestationRejected(reason)) => {
            assert!(reason.contains(needle), "unexpected reason: {reason}");
        }
        other => panic!("expected AttestationRejected({needle}), got {other:?}"),
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime and P-256 arithmetic")]
async fn irreversible_commit_without_attestation_is_refused() {
    let alice = signer();
    let h = Harness::boot(&[(ALICE, &alice)]);
    let branch = h.awaiting_publish("1.0.0").await;

    let err = h
        .store
        .approve_branch(ALICE, branch, None)
        .await
        .expect_err("unsigned approval");
    assert!(matches!(err, StoreError::AttestationRequired(b) if b == branch));
    assert!(h.is_awaiting(branch), "branch must stay frozen");
    assert!(h.store.snapshot().main_state.published_releases.is_empty());
    h.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime and P-256 arithmetic")]
async fn store_without_registered_devices_cannot_commit_irreversible_effects() {
    let h = Harness::boot(&[]);
    let branch = h.awaiting_publish("1.0.0").await;
    let unregistered = signer();

    assert_rejected(
        h.store
            .approve_branch_with_signer(ALICE, branch, None, &unregistered)
            .await,
        "is not registered",
    );
    assert!(h.is_awaiting(branch));
    h.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime and P-256 arithmetic")]
async fn signed_approval_commits_and_dispatches_the_effect() {
    let alice = signer();
    let h = Harness::boot(&[(ALICE, &alice)]);
    let branch = h.awaiting_publish("1.0.0").await;

    let challenge = h
        .store
        .approval_challenge(ALICE, branch)
        .await
        .expect("challenge")
        .expect("irreversible branch needs a signature");
    assert_eq!(challenge.branch_id, branch.0);
    assert_eq!(challenge.approver_user_id, ALICE);
    assert!(challenge.summary.contains("1.0.0"), "{}", challenge.summary);
    // 同じブランチには同じ nonce を返す
    let again = h
        .store
        .approval_challenge(ALICE, branch)
        .await
        .expect("challenge")
        .expect("challenge");
    assert_eq!(again, challenge);

    let outcome = h
        .store
        .approve_branch_attested(
            ALICE,
            branch,
            None,
            Some(alice.sign(&challenge).expect("sign")),
        )
        .await
        .expect("signed approval");
    assert!(matches!(
        outcome,
        DispatchOutcome::Approved {
            dispatched_effect: Some(_),
            ..
        }
    ));
    assert!(!h.store.snapshot().shadow_branches.contains_key(&branch));
    h.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime and P-256 arithmetic")]
async fn reversible_branches_need_no_attestation() {
    let h = Harness::boot(&[]);
    let DispatchOutcome::IsolatedInShadow { branch_id, .. } = h
        .store
        .dispatch_agent(
            "agent",
            h.token.clone(),
            None,
            WorkspaceAction::AddTask {
                id: "T-1".to_string(),
                title: "draft".to_string(),
                priority: 1,
            },
        )
        .await
        .expect("reversible action")
    else {
        panic!("reversible action must be isolated in a shadow branch");
    };

    assert_eq!(
        h.store
            .approval_challenge(ALICE, branch_id)
            .await
            .expect("challenge"),
        None
    );
    h.store
        .approve_branch(ALICE, branch_id, None)
        .await
        .expect("reversible approval without signature");
    assert!(h.store.snapshot().main_state.tasks.contains_key("T-1"));
    h.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime and P-256 arithmetic")]
async fn another_users_device_cannot_approve() {
    let alice = signer();
    let bob = signer();
    let h = Harness::boot(&[(ALICE, &alice), (BOB, &bob)]);
    let branch = h.awaiting_publish("1.0.0").await;

    // bob のデバイスで alice として承認しようとする
    assert_rejected(
        h.store
            .approve_branch_with_signer(ALICE, branch, None, &bob)
            .await,
        "not to approver 'alice'",
    );
    assert!(h.is_awaiting(branch));

    // 本人のデバイスなら承認できる
    h.store
        .approve_branch_with_signer(ALICE, branch, None, &alice)
        .await
        .expect("alice approves with her own device");
    h.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime and P-256 arithmetic")]
async fn attestation_cannot_be_replayed_on_another_branch() {
    let alice = signer();
    let h = Harness::boot(&[(ALICE, &alice)]);
    let first = h.awaiting_publish("1.0.0").await;
    let second = h.awaiting_publish("2.0.0").await;

    let first_challenge = h
        .store
        .approval_challenge(ALICE, first)
        .await
        .expect("challenge")
        .expect("challenge");
    let first_signature = alice.sign(&first_challenge).expect("sign");
    // 2 本目の challenge も発行させたうえで、1 本目の署名を流用する
    h.store
        .approval_challenge(ALICE, second)
        .await
        .expect("challenge");

    assert_rejected(
        h.store
            .approve_branch_attested(ALICE, second, None, Some(first_signature))
            .await,
        "signature does not match",
    );
    assert!(h.is_awaiting(second));
    h.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime and P-256 arithmetic")]
async fn signature_goes_stale_when_main_changes_under_the_branch() {
    let alice = signer();
    let h = Harness::boot(&[(ALICE, &alice)]);
    let branch = h.awaiting_publish("1.0.0").await;

    let before = h
        .store
        .approval_challenge(ALICE, branch)
        .await
        .expect("challenge")
        .expect("challenge");
    let stale = alice.sign(&before).expect("sign");

    // 署名後に人間が Main を変更 -> 凍結中のブランチがリベースされ、公開内容も変わる
    h.human(WorkspaceAction::AddTask {
        id: "T-late".to_string(),
        title: "late change".to_string(),
        priority: 1,
    })
    .await;
    let after = h
        .store
        .approval_challenge(ALICE, branch)
        .await
        .expect("challenge")
        .expect("challenge");
    assert_eq!(after.nonce, before.nonce);
    assert_ne!(after.base_revision, before.base_revision);

    assert_rejected(
        h.store
            .approve_branch_attested(ALICE, branch, None, Some(stale))
            .await,
        "signature does not match",
    );

    // 新しい内容に署名し直せば承認できる
    h.store
        .approve_branch_attested(ALICE, branch, None, Some(alice.sign(&after).expect("sign")))
        .await
        .expect("fresh signature");
    h.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime and P-256 arithmetic")]
async fn attestation_requires_a_challenge_issued_by_the_store() {
    let alice = signer();
    let h = Harness::boot(&[(ALICE, &alice)]);
    let branch = h.awaiting_publish("1.0.0").await;

    // ストアに challenge を発行させずに、推測した内容へ署名しても受け付けない
    let guessed = penumbra_capability::attestation::ApprovalChallenge {
        branch_id: branch.0,
        effect_id: uuid::Uuid::nil(),
        base_revision: 0,
        approver_user_id: ALICE.to_string(),
        nonce: uuid::Uuid::nil(),
        summary: String::new(),
        payload_digest: [0; 32],
    };
    assert_rejected(
        h.store
            .approve_branch_attested(
                ALICE,
                branch,
                None,
                Some(alice.sign(&guessed).expect("sign")),
            )
            .await,
        "no approval challenge has been issued",
    );
    assert!(h.is_awaiting(branch));
    h.shutdown().await;
}
