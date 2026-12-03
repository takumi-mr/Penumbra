//! Git push and fetch through `OsCoreStore<VfsDomain>` against an in-memory Smart HTTP server
//! (`feat/git-export`, `feat/git-import`, ADR-0082): the approval gate, the host-held remote
//! capability, and a full round trip from one store to another. Uses tokio, so not run under Miri.

use penumbra_capability::attestation::{ApprovalSigner, DeviceRegistry};
use penumbra_capability::{
    CapabilityAuthority, CapabilityManifest, CapabilityToken, SideEffectLevel,
};
use penumbra_core::BranchId;
use penumbra_core::history::CommitOrigin;
use penumbra_core::runtime_model::{DispatchOutcome, StoreEvent};
use penumbra_git::memory::MemoryGitServer;
use penumbra_hal::signer::SoftwareSigner;
use penumbra_store::{OsCoreStore, StoreConfig, StoreHandle};
use penumbra_vfs::{NO_GIT_REMOTE_GRANTED, VfsAction, VfsContext, VfsDomain};
use std::sync::Arc;
use tokio::sync::broadcast;
use tokio::time::{Duration, timeout};

const MAIN: &str = "refs/heads/main";

struct Node {
    store: StoreHandle<VfsDomain>,
    token: CapabilityToken,
    signer: SoftwareSigner,
    events: broadcast::Receiver<StoreEvent>,
}

fn boot(context: VfsContext) -> Node {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let signer = SoftwareSigner::generate().expect("software signer");
    let mut approval_devices = DeviceRegistry::new();
    approval_devices
        .register_signer("human", &signer)
        .expect("register signer");
    let (store, _handle) = OsCoreStore::<VfsDomain>::spawn_with_context(
        auth.clone(),
        1,
        64,
        StoreConfig {
            approval_devices,
            ..StoreConfig::default()
        },
        context,
    );
    let token = auth.approve_manifest(&CapabilityManifest {
        task_name: "git".to_string(),
        justification: "push and fetch history".to_string(),
        requested_subject: "release-agent".to_string(),
        requested_actions: ["*"].into_iter().map(String::from).collect(),
        resource_prefix: "/vfs".to_string(),
        max_side_effect: SideEffectLevel::Irreversible,
        ttl_ms: 60_000,
        max_effect_budget: 100,
    });
    let events = store.subscribe_events();
    Node {
        store,
        token,
        signer,
        events,
    }
}

fn with_remote(server: &Arc<MemoryGitServer>) -> Node {
    boot(VfsContext::default().with_git_remote(server.clone()))
}

fn write(path: &str, content: &str) -> VfsAction {
    VfsAction::WriteFile {
        path: path.to_string(),
        content: content.to_string(),
        base_hash: None,
    }
}

fn git(action: fn(String, String) -> VfsAction) -> VfsAction {
    action("origin".to_string(), "main".to_string())
}

fn push() -> VfsAction {
    git(|remote, branch| VfsAction::GitPush { remote, branch })
}

fn fetch() -> VfsAction {
    git(|remote, branch| VfsAction::GitFetch { remote, branch })
}

impl Node {
    async fn wait(&mut self, mut pred: impl FnMut(&StoreEvent) -> bool) -> StoreEvent {
        timeout(Duration::from_secs(5), async {
            loop {
                match self.events.recv().await {
                    Ok(event) if pred(&event) => return event,
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => panic!("events closed"),
                }
            }
        })
        .await
        .expect("expected a store event within the timeout")
    }

    /// Dispatches an irreversible Git action as the agent and approves it with the human's
    /// device. Returns the event that ends the effect.
    async fn agent_git(&mut self, action: VfsAction) -> StoreEvent {
        let outcome = self
            .store
            .dispatch_agent("release-agent", self.token.clone(), None, action)
            .await
            .expect("dispatch");
        let DispatchOutcome::AwaitingApproval { branch_id, .. } = outcome else {
            panic!("a Git action must wait for approval, got {outcome:?}");
        };
        self.approve(branch_id).await
    }

    async fn approve(&mut self, branch: BranchId) -> StoreEvent {
        let approved = self
            .store
            .approve_branch_with_signer("human", branch, None, &self.signer as &dyn ApprovalSigner)
            .await
            .expect("approve");
        let DispatchOutcome::Approved {
            dispatched_effect: Some(effect_id),
            ..
        } = approved
        else {
            panic!("approval must dispatch the Git effect, got {approved:?}");
        };
        self.wait(|e| match e {
            StoreEvent::EffectCompleted { effect_id: id, .. }
            | StoreEvent::EffectFailed { effect_id: id, .. } => *id == effect_id,
            _ => false,
        })
        .await
    }

    async fn commit(&self, path: &str, content: &str, message: &str) {
        self.store
            .dispatch_human("alice", write(path, content))
            .await
            .expect("write");
        self.store
            .commit_history("alice", Some(message.to_string()))
            .await
            .expect("commit");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
async fn push_waits_for_approval_and_then_reaches_the_remote() {
    let server = Arc::new(MemoryGitServer::new("origin"));
    let mut node = with_remote(&server);
    node.commit("README", "hello\n", "first").await;

    let outcome = node
        .store
        .dispatch_agent("release-agent", node.token.clone(), None, push())
        .await
        .expect("dispatch");
    let DispatchOutcome::AwaitingApproval { branch_id, .. } = outcome else {
        panic!("expected approval gate, got {outcome:?}");
    };
    assert_eq!(
        server.ref_value(MAIN),
        None,
        "nothing leaves before approval"
    );

    // An approval without the device's signature cannot publish.
    assert!(
        node.store
            .approve_branch("human", branch_id, None)
            .await
            .is_err()
    );
    assert_eq!(server.ref_value(MAIN), None);

    let done = node.approve(branch_id).await;
    assert!(
        matches!(done, StoreEvent::EffectCompleted { .. }),
        "{done:?}"
    );

    let snap = node.store.snapshot();
    let tip = snap
        .main_state
        .git
        .remote_tip("origin", MAIN)
        .expect("remote tip recorded");
    assert_eq!(
        server.ref_value(MAIN).map(|id| id.to_hex()),
        Some(tip.clone())
    );
    assert_eq!(
        snap.main_state.history.len(),
        1,
        "approving a push adds no commit"
    );
    assert!(!snap.main_computed.has_uncommitted_changes);
    node.store.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
async fn history_round_trips_from_one_store_to_another() {
    let server = Arc::new(MemoryGitServer::new("origin"));

    // Store A pushes two commits.
    let mut a = with_remote(&server);
    a.commit("README", "hello\n", "first").await;
    a.commit("src/main.rs", "fn main() {}\n", "second").await;
    let done = a.agent_git(push()).await;
    assert!(
        matches!(done, StoreEvent::EffectCompleted { .. }),
        "{done:?}"
    );
    let a_snap = a.store.snapshot();

    // Store B starts empty and clones.
    let mut b = with_remote(&server);
    assert!(
        matches!(
            b.agent_git(fetch()).await,
            StoreEvent::EffectCompleted { .. }
        ),
        "clone"
    );
    let b_snap = b.store.snapshot();
    assert_eq!(b_snap.main_state.content("README"), Some("hello\n"));
    assert_eq!(
        b_snap.main_state.content("src/main.rs"),
        Some("fn main() {}\n")
    );
    assert_eq!(
        b_snap.main_state.root_tree, a_snap.main_state.root_tree,
        "content addressing makes both sides' SHA-256 trees identical"
    );
    assert_eq!(b_snap.main_state.history.len(), 2);
    assert!(!b_snap.main_computed.has_uncommitted_changes);
    let imported = b_snap.main_state.history.ordered_commits();
    assert!(
        imported
            .iter()
            .all(|c| matches!(c.origin, CommitOrigin::Imported { .. }))
    );
    assert_eq!(
        b_snap.main_state.head_git_id(),
        a_snap.main_state.head_git_id(),
        "the remote's own commit ids are kept"
    );

    node_shutdown(a).await;

    let c = with_remote(&server);
    c.commit("x", "1", "unrelated").await;
    // Local history the remote has never seen cannot be fetched over.
    let outcome = c
        .store
        .dispatch_agent("release-agent", c.token.clone(), None, fetch())
        .await;
    assert!(
        !matches!(outcome, Ok(DispatchOutcome::AwaitingApproval { .. })),
        "a non-fast-forward fetch is refused by the guard: {outcome:?}"
    );
    node_shutdown(b).await;
    node_shutdown(c).await;
}

async fn node_shutdown(node: Node) {
    node.store.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
async fn a_second_push_and_an_incremental_fetch_move_only_new_history() {
    let server = Arc::new(MemoryGitServer::new("origin"));
    let mut a = with_remote(&server);
    a.commit("a.txt", "1", "one").await;
    assert!(matches!(
        a.agent_git(push()).await,
        StoreEvent::EffectCompleted { .. }
    ));
    let objects_after_first = server.object_count();

    let mut b = with_remote(&server);
    assert!(matches!(
        b.agent_git(fetch()).await,
        StoreEvent::EffectCompleted { .. }
    ));

    a.commit("b.txt", "2", "two").await;
    assert!(matches!(
        a.agent_git(push()).await,
        StoreEvent::EffectCompleted { .. }
    ));
    // blob + root tree + commit
    assert_eq!(server.object_count(), objects_after_first + 3);

    assert!(matches!(
        b.agent_git(fetch()).await,
        StoreEvent::EffectCompleted { .. }
    ));
    let snap = b.store.snapshot();
    assert_eq!(snap.main_state.history.len(), 2);
    assert_eq!(snap.main_state.content("a.txt"), Some("1"));
    assert_eq!(snap.main_state.content("b.txt"), Some("2"));
    let message = snap
        .main_state
        .history
        .head_commit()
        .and_then(|c| c.message.clone())
        .expect("message");
    assert!(
        message.starts_with("two\n\nPenumbra-Commit: "),
        "the remote's message is kept verbatim: {message}"
    );

    // Fetching again changes nothing.
    assert!(matches!(
        b.agent_git(fetch()).await,
        StoreEvent::EffectCompleted { .. }
    ));
    assert_eq!(b.store.snapshot().main_state.history.len(), 2);
    node_shutdown(a).await;
    node_shutdown(b).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
async fn a_rejected_push_records_nothing() {
    let server = Arc::new(MemoryGitServer::new("origin"));
    server.reject_pushes_with("protected branch");
    let mut node = with_remote(&server);
    node.commit("a.txt", "1", "one").await;

    let done = node.agent_git(push()).await;
    let StoreEvent::EffectFailed { error, .. } = done else {
        panic!("a rejected push must fail the effect, got {done:?}");
    };
    assert!(error.contains("protected branch"), "{error}");
    let snap = node.store.snapshot();
    assert_eq!(snap.main_state.git.remotes.len(), 0);
    assert_eq!(snap.main_state.git.commits.len(), 0);
    assert_eq!(server.ref_value(MAIN), None);
    node_shutdown(node).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
async fn push_is_refused_when_the_remote_moved_underneath() {
    let server = Arc::new(MemoryGitServer::new("origin"));
    let mut a = with_remote(&server);
    a.commit("a.txt", "1", "one").await;
    assert!(matches!(
        a.agent_git(push()).await,
        StoreEvent::EffectCompleted { .. }
    ));

    // Someone else moves the branch: seed a different commit on the remote ref.
    let (stranger, objects) = {
        use penumbra_git::object::{CommitData, ObjectKind, RawObject, Signature, encode_tree};
        let tree = RawObject::new(ObjectKind::Tree, encode_tree(&[]));
        let sig = Signature {
            name: "S".into(),
            email: "s@example.com".into(),
            time: 1,
            zone: "+0000".into(),
        };
        let commit = CommitData {
            tree: tree.id(),
            parents: vec![],
            author: sig.clone(),
            committer: sig,
            message: b"stranger\n".to_vec(),
        }
        .to_object();
        (commit.id(), vec![tree, commit])
    };
    server.seed(objects, MAIN, stranger);

    a.commit("b.txt", "2", "two").await;
    let done = a.agent_git(push()).await;
    let StoreEvent::EffectFailed { error, .. } = done else {
        panic!("a stale push must fail, got {done:?}");
    };
    assert!(error.contains("moved on the remote"), "{error}");
    assert_eq!(server.ref_value(MAIN), Some(stranger));
    node_shutdown(a).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
async fn git_effects_fail_without_a_remote_capability() {
    let mut node = boot(VfsContext::default());
    node.commit("a.txt", "1", "one").await;
    let done = node.agent_git(push()).await;
    let StoreEvent::EffectFailed { error, .. } = done else {
        panic!("expected a failure, got {done:?}");
    };
    assert_eq!(error, NO_GIT_REMOTE_GRANTED);
    node_shutdown(node).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(miri, ignore = "requires the tokio runtime")]
async fn an_agent_cannot_name_a_url_or_an_unsafe_branch() {
    let server = Arc::new(MemoryGitServer::new("origin"));
    let node = with_remote(&server);
    node.commit("a.txt", "1", "one").await;
    for (remote, branch) in [
        ("https://evil.example/repo.git", "main"),
        ("origin", "../../etc"),
        ("origin", "-delete"),
    ] {
        let outcome = node
            .store
            .dispatch_agent(
                "release-agent",
                node.token.clone(),
                None,
                VfsAction::GitPush {
                    remote: remote.to_string(),
                    branch: branch.to_string(),
                },
            )
            .await;
        assert!(
            !matches!(outcome, Ok(DispatchOutcome::AwaitingApproval { .. })),
            "{remote} {branch}: {outcome:?}"
        );
    }
    assert_eq!(server.object_count(), 0);
    node_shutdown(node).await;
}
