//! Working-copy sync through the guest ABI against a real store and VFS (ADR-0068).
//! Uses tokio threads, so not run under Miri.

use penumbra_capability::{
    CapabilityAuthority, CapabilityManifest, CapabilityToken, Caveat, SideEffectLevel,
};
use penumbra_core::runtime_model::BranchId;
use penumbra_guest_abi::codes::{
    HOST_RC_CAPABILITY_DENIED, HOST_RC_GUARD_FAILED, SYNC_RC_FILE_TOO_LARGE, SYNC_RC_OUTSIDE_PREFIX,
};
use penumbra_guest_abi::workspace::{
    Baseline, LocalTree, MAX_FILE_BYTES, PushReport, TreeError, WorkspaceError, content_hash, pull,
    push, sync,
};
use penumbra_guest_abi::{GuestProxy, GuestSdk, GuestTransport, McpGateway, TransportError};
use penumbra_hal::storage::HostDirectoryStorage;
use penumbra_store::{OsCoreStore, StoreConfig, StoreHandle};
use penumbra_vfs::{VfsAction, VfsContext, VfsDomain};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::{mpsc, oneshot};

type Exchange = (Vec<u8>, oneshot::Sender<Vec<u8>>);

struct ChannelTransport(mpsc::UnboundedSender<Exchange>);

impl GuestTransport for ChannelTransport {
    fn round_trip(&mut self, request: &[u8]) -> Result<Vec<u8>, TransportError> {
        let (tx, rx) = oneshot::channel();
        self.0
            .send((request.to_vec(), tx))
            .map_err(|_| TransportError("host went away".into()))?;
        rx.blocking_recv()
            .map_err(|_| TransportError("no reply".into()))
    }
}

/// An in-memory working copy.
#[derive(Default)]
struct MemTree(BTreeMap<String, Vec<u8>>);

impl MemTree {
    fn text(&self, path: &str) -> Option<&str> {
        self.0.get(path).and_then(|b| std::str::from_utf8(b).ok())
    }
    fn put(&mut self, path: &str, content: &str) {
        self.write(path, content.as_bytes()).expect("write");
    }
}

impl LocalTree for MemTree {
    fn list(&self) -> Result<BTreeMap<String, u64>, TreeError> {
        Ok(self
            .0
            .iter()
            .map(|(p, c)| (p.clone(), c.len() as u64))
            .collect())
    }
    fn read(&self, path: &str) -> Result<Vec<u8>, TreeError> {
        self.0
            .get(path)
            .cloned()
            .ok_or_else(|| TreeError(format!("no {path}")))
    }
    fn write(&mut self, path: &str, content: &[u8]) -> Result<(), TreeError> {
        self.0.insert(path.to_string(), content.to_vec());
        Ok(())
    }
    fn remove(&mut self, path: &str) -> Result<(), TreeError> {
        self.0.remove(path);
        Ok(())
    }
}

struct Host {
    store: StoreHandle<VfsDomain>,
    token: CapabilityToken,
    sender: mpsc::UnboundedSender<Exchange>,
    server: tokio::task::JoinHandle<GuestProxy<VfsDomain>>,
}

fn manifest(actions: &[&str]) -> CapabilityManifest {
    CapabilityManifest {
        task_name: "workspace sync".into(),
        justification: "a guest edits files".into(),
        requested_subject: "guest".into(),
        requested_actions: actions.iter().map(|s| (*s).to_string()).collect(),
        resource_prefix: "/vfs".into(),
        max_side_effect: SideEffectLevel::Reversible,
        ttl_ms: 60_000,
        max_effect_budget: 100,
    }
}

const ALL: &[&str] = &[
    "vfs.list_files",
    "vfs.read_file",
    "vfs.write_file",
    "vfs.write_binary_file",
    "vfs.delete_file",
];

/// Starts a store seeded with `files` in `Main`, and a proxy serving one guest.
async fn start(
    files: &[(&str, &str)],
    token_for: impl FnOnce(CapabilityToken) -> CapabilityToken,
) -> Host {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let storage = HostDirectoryStorage::new(std::env::temp_dir()).expect("storage");
    let (store, _task) = OsCoreStore::<VfsDomain>::spawn_with_context(
        auth.clone(),
        1,
        64,
        StoreConfig::default(),
        VfsContext::with_storage(Arc::new(storage)),
    );
    for (path, content) in files {
        store
            .dispatch_human(
                "human",
                VfsAction::WriteFile {
                    path: (*path).into(),
                    content: (*content).into(),
                    base_hash: None,
                },
            )
            .await
            .expect("seed");
    }
    let token = token_for(auth.approve_manifest(&manifest(ALL)));
    let gateway = McpGateway::new("guest".into(), token.clone(), None, store.clone());
    let mut proxy = GuestProxy::new(gateway);
    let (sender, mut rx) = mpsc::unbounded_channel::<Exchange>();
    let server = tokio::spawn(async move {
        while let Some((request, reply)) = rx.recv().await {
            let _ = reply.send(proxy.handle(&request).await);
        }
        proxy
    });
    Host {
        store,
        token,
        sender,
        server,
    }
}

impl Host {
    fn sdk(&self) -> GuestSdk<ChannelTransport> {
        GuestSdk::new(ChannelTransport(self.sender.clone()))
    }

    /// Stops serving and returns the guest's branch.
    async fn finish(self) -> Option<BranchId> {
        let Self { sender, server, .. } = self;
        drop(sender);
        server.await.expect("server").gateway().active_branch()
    }
}

const NOTES: &str = "alpha\nbeta\ngamma\n";

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "uses threads and the store runtime")]
async fn pull_copies_the_host_tree_into_the_local_one() {
    let host = start(
        &[("notes.txt", NOTES), ("src/lib.rs", "fn main() {}\n")],
        |t| t,
    )
    .await;
    let mut sdk = host.sdk();
    let tree = tokio::task::spawn_blocking(move || {
        let mut tree = MemTree::default();
        let baseline = pull(&mut sdk, &mut tree, "").expect("pull");
        assert_eq!(baseline.len(), 2);
        tree
    })
    .await
    .expect("guest");
    assert_eq!(tree.text("notes.txt"), Some(NOTES));
    assert_eq!(tree.text("src/lib.rs"), Some("fn main() {}\n"));
    host.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "uses threads and the store runtime")]
async fn a_prefix_limits_what_is_pulled() {
    let host = start(&[("a/x.txt", "x"), ("b/y.txt", "y")], |t| t).await;
    let mut sdk = host.sdk();
    let tree = tokio::task::spawn_blocking(move || {
        let mut tree = MemTree::default();
        pull(&mut sdk, &mut tree, "a/").expect("pull");
        tree
    })
    .await
    .expect("guest");
    assert_eq!(tree.0.keys().collect::<Vec<_>>(), ["a/x.txt"]);
    host.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "uses threads and the store runtime")]
async fn pushed_changes_land_in_a_shadow_branch_and_reach_main_only_on_approval() {
    let host = start(
        &[
            ("notes.txt", NOTES),
            ("old.txt", "remove me\n"),
            ("same.txt", "keep\n"),
        ],
        |t| t,
    )
    .await;
    let mut sdk = host.sdk();
    let report = tokio::task::spawn_blocking(move || {
        let mut tree = MemTree::default();
        let mut baseline = pull(&mut sdk, &mut tree, "").expect("pull");
        tree.put("notes.txt", "alpha\nBETA\ngamma\n");
        tree.put("new/added.txt", "brand new\n");
        tree.remove("old.txt").expect("delete");
        push(&mut sdk, &tree, &mut baseline).expect("push")
    })
    .await
    .expect("guest");

    assert!(report.is_clean(), "{report:?}");
    assert_eq!(report.created, ["new/added.txt"]);
    assert_eq!(report.updated, ["notes.txt"]);
    assert_eq!(report.deleted, ["old.txt"]);

    let store = host.store.clone();
    let branch = host.finish().await.expect("a shadow branch");

    // Main is untouched; the guest's branch holds the changes.
    let snap = store.snapshot();
    assert_eq!(snap.main_state.content("notes.txt"), Some(NOTES));
    assert_eq!(snap.main_state.content("old.txt"), Some("remove me\n"));
    assert_eq!(snap.main_state.content("new/added.txt"), None);
    let draft = &snap
        .shadow_branches
        .get(&branch)
        .expect("branch")
        .draft_state;
    assert_eq!(draft.content("notes.txt"), Some("alpha\nBETA\ngamma\n"));
    assert_eq!(draft.content("new/added.txt"), Some("brand new\n"));
    assert_eq!(draft.content("old.txt"), None);
    assert_eq!(draft.content("same.txt"), Some("keep\n"));

    // Approval commits them atomically.
    store
        .approve_branch("human", branch, None)
        .await
        .expect("approve");
    let main = &store.snapshot().main_state;
    assert_eq!(main.content("notes.txt"), Some("alpha\nBETA\ngamma\n"));
    assert_eq!(main.content("new/added.txt"), Some("brand new\n"));
    assert_eq!(main.content("old.txt"), None);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "uses threads and the store runtime")]
async fn unchanged_files_are_not_sent() {
    let host = start(&[("a.txt", "a\n"), ("b.txt", "b\n")], |t| t).await;
    let mut sdk = host.sdk();
    let report = tokio::task::spawn_blocking(move || {
        let mut tree = MemTree::default();
        let mut baseline = pull(&mut sdk, &mut tree, "").expect("pull");
        push(&mut sdk, &tree, &mut baseline).expect("push")
    })
    .await
    .expect("guest");
    assert_eq!(report, PushReport::default());
    // A clean working copy sends no write, so the guest never gets a branch.
    assert_eq!(host.finish().await, None);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "uses threads and the store runtime")]
async fn a_concurrent_human_edit_is_merged_with_the_guests_edit() {
    let text = "l1\nl2\nl3\nl4\nl5\n";
    let host = start(&[("doc.txt", text)], |t| t).await;
    let store = host.store.clone();
    let mut sdk = host.sdk();
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let guest = tokio::task::spawn_blocking(move || {
        let mut tree = MemTree::default();
        let mut baseline = pull(&mut sdk, &mut tree, "").expect("pull");
        tree.put("doc.txt", &text.replace("l5", "L5-guest"));
        // Wait while the human edits another line, then push.
        done_tx.send(()).expect("signal");
        rx.recv().expect("go");
        push(&mut sdk, &tree, &mut baseline).expect("push")
    });
    tokio::task::spawn_blocking(move || done_rx.recv().expect("guest ready"))
        .await
        .expect("wait");
    // The human edits line 1 on Main after the guest pulled.
    let hash = penumbra_vfs::content_hash(text);
    store
        .dispatch_human(
            "human",
            VfsAction::WriteFile {
                path: "doc.txt".into(),
                content: text.replace("l1", "L1-human"),
                base_hash: Some(hash),
            },
        )
        .await
        .expect("human edit");
    tx.send(()).expect("go");
    let report = guest.await.expect("guest");
    assert!(report.is_clean(), "{report:?}");
    let branch = host.finish().await.expect("branch");
    let snap = store.snapshot();
    let merged = &snap
        .shadow_branches
        .get(&branch)
        .expect("branch")
        .draft_state;
    assert_eq!(
        merged.content("doc.txt"),
        Some("L1-human\nl2\nl3\nl4\nL5-guest\n")
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "uses threads and the store runtime")]
async fn a_conflicting_edit_is_rejected_per_file_and_does_not_stop_the_push() {
    let text = "one\ntwo\nthree\n";
    let host = start(&[("doc.txt", text), ("other.txt", "o\n")], |t| t).await;
    let store = host.store.clone();
    let mut sdk = host.sdk();
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
    let guest = tokio::task::spawn_blocking(move || {
        let mut tree = MemTree::default();
        let mut baseline = pull(&mut sdk, &mut tree, "").expect("pull");
        tree.put("doc.txt", &text.replace("two", "two-guest"));
        tree.put("other.txt", "o2\n");
        ready_tx.send(()).expect("signal");
        rx.recv().expect("go");
        push(&mut sdk, &tree, &mut baseline).expect("push")
    });
    tokio::task::spawn_blocking(move || ready_rx.recv().expect("ready"))
        .await
        .expect("wait");
    // The human edits the same line.
    store
        .dispatch_human(
            "human",
            VfsAction::WriteFile {
                path: "doc.txt".into(),
                content: text.replace("two", "two-human"),
                base_hash: Some(penumbra_vfs::content_hash(text)),
            },
        )
        .await
        .expect("human edit");
    tx.send(()).expect("go");
    let report = guest.await.expect("guest");

    assert_eq!(report.rejected.len(), 1, "{report:?}");
    assert_eq!(report.rejected[0].path, "doc.txt");
    assert_eq!(report.rejected[0].code, HOST_RC_GUARD_FAILED);
    assert_eq!(
        report.updated,
        ["other.txt"],
        "the other file still went through"
    );
    host.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "uses threads and the store runtime")]
async fn a_read_only_token_can_pull_but_every_pushed_file_is_denied() {
    let host = start(&[("a.txt", "a\n")], |t| {
        t.attenuate(Caveat::MaxSideEffect(SideEffectLevel::ReadOnly))
            .expect("attenuate")
    })
    .await;
    let mut sdk = host.sdk();
    let report = tokio::task::spawn_blocking(move || {
        let mut tree = MemTree::default();
        let mut baseline = pull(&mut sdk, &mut tree, "").expect("a read-only token can read");
        tree.put("a.txt", "changed\n");
        tree.put("b.txt", "new\n");
        push(&mut sdk, &tree, &mut baseline).expect("push")
    })
    .await
    .expect("guest");
    assert_eq!(report.rejected.len(), 2, "{report:?}");
    assert!(
        report
            .rejected
            .iter()
            .all(|r| r.code == HOST_RC_CAPABILITY_DENIED)
    );
    assert!(report.created.is_empty() && report.updated.is_empty());
    assert_eq!(
        host.finish().await,
        None,
        "nothing was written, so no branch"
    );
    let _ = host.token;
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "uses threads and the store runtime")]
async fn a_token_without_the_read_tools_cannot_pull() {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let storage = HostDirectoryStorage::new(std::env::temp_dir()).expect("storage");
    let (store, _task) = OsCoreStore::<VfsDomain>::spawn_with_context(
        auth.clone(),
        1,
        64,
        StoreConfig::default(),
        VfsContext::with_storage(Arc::new(storage)),
    );
    let token = auth.approve_manifest(&manifest(&["vfs.write_file"]));
    let mut proxy = GuestProxy::new(McpGateway::new("guest".into(), token, None, store));
    let (sender, mut rx) = mpsc::unbounded_channel::<Exchange>();
    let server = tokio::spawn(async move {
        while let Some((request, reply)) = rx.recv().await {
            let _ = reply.send(proxy.handle(&request).await);
        }
    });
    let mut sdk = GuestSdk::new(ChannelTransport(sender));
    let err = tokio::task::spawn_blocking(move || {
        pull(&mut sdk, &mut MemTree::default(), "").expect_err("denied")
    })
    .await
    .expect("guest");
    assert!(matches!(err, WorkspaceError::Sdk(_)), "{err:?}");
    server.await.expect("server");
}

/// A transport whose "host" answers every call with a fixed outcome.
struct FixedOutcome(String);

impl GuestTransport for FixedOutcome {
    fn round_trip(&mut self, request: &[u8]) -> Result<Vec<u8>, TransportError> {
        use penumbra_guest_abi::wire::{decode_request_envelope, encode_dispatch_reply, encode_ok};
        let id = decode_request_envelope(request)
            .expect("request")
            .request_id;
        Ok(encode_ok(id, &encode_dispatch_reply(false, &self.0)))
    }
}

#[test]
fn a_host_that_names_an_unsafe_path_is_not_followed() {
    for bad in [
        "../escape.txt",
        "/etc/passwd",
        "a/../../b",
        "a//b",
        r"a\b",
        "",
        "./x",
    ] {
        let outcome = serde_json::json!({
            "ReadOnly": { "revision": 1, "value": { "files": [{ "path": bad, "hash": "h", "bytes": 1 }] } }
        })
        .to_string();
        let mut sdk = GuestSdk::new(FixedOutcome(outcome));
        let mut tree = MemTree::default();
        let err = pull(&mut sdk, &mut tree, "").expect_err(bad);
        assert!(
            matches!(err, WorkspaceError::BadReply(_)),
            "{bad:?}: {err:?}"
        );
        assert!(tree.0.is_empty(), "nothing was written for {bad:?}");
    }
}

#[test]
fn a_reply_that_is_not_a_read_result_is_rejected() {
    for outcome in [
        "not json",
        r#"{"IsolatedInShadow":{}}"#,
        r#"{"ReadOnly":{"value":{}}}"#,
    ] {
        let mut sdk = GuestSdk::new(FixedOutcome(outcome.into()));
        let err = pull(&mut sdk, &mut MemTree::default(), "").expect_err(outcome);
        assert!(
            matches!(err, WorkspaceError::BadReply(_)),
            "{outcome}: {err:?}"
        );
    }
}

/// Counts the calls that go through a transport.
struct Counting<T> {
    inner: T,
    calls: Arc<AtomicUsize>,
}

impl<T: GuestTransport> GuestTransport for Counting<T> {
    fn round_trip(&mut self, request: &[u8]) -> Result<Vec<u8>, TransportError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.round_trip(request)
    }
}

async fn human_write_binary(store: &StoreHandle<VfsDomain>, path: &str, bytes: &[u8]) {
    use base64::Engine as _;
    store
        .dispatch_human(
            "human",
            VfsAction::WriteBinaryFile {
                path: path.into(),
                content_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
                base_hash: None,
            },
        )
        .await
        .expect("seed binary");
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "uses threads and the store runtime")]
async fn binary_files_are_pulled_and_pushed_as_bytes() {
    let host = start(&[("a.txt", "a\n")], |t| t).await;
    let image = [0_u8, 159, 146, 150, 255, b'\n'];
    human_write_binary(&host.store, "img.bin", &image).await;
    let mut sdk = host.sdk();
    let (tree, report) = tokio::task::spawn_blocking(move || {
        let mut tree = MemTree::default();
        let mut baseline = pull(&mut sdk, &mut tree, "").expect("pull");
        let mut reversed = tree.read("img.bin").expect("pulled");
        reversed.reverse();
        tree.write("img.bin", &reversed).expect("edit");
        tree.write("new.bin", &[0xff, 0xfe, 0x00]).expect("create");
        let report = push(&mut sdk, &tree, &mut baseline).expect("push");
        (tree, report)
    })
    .await
    .expect("guest");
    assert!(report.is_clean(), "{report:?}");
    assert_eq!(report.updated, ["img.bin"]);
    assert_eq!(report.created, ["new.bin"]);

    let store = host.store.clone();
    let branch = host.finish().await.expect("branch");
    let snap = store.snapshot();
    assert_eq!(snap.main_state.content_bytes("img.bin"), Some(&image[..]));
    let draft = &snap
        .shadow_branches
        .get(&branch)
        .expect("branch")
        .draft_state;
    let mut reversed = image.to_vec();
    reversed.reverse();
    assert_eq!(draft.content_bytes("img.bin"), Some(&reversed[..]));
    assert_eq!(
        draft.content_bytes("new.bin"),
        Some(&[0xff_u8, 0xfe, 0x00][..])
    );
    assert_eq!(tree.read("img.bin").expect("local"), reversed);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "uses threads and the store runtime")]
async fn a_second_push_sends_nothing_and_a_sync_reads_only_what_changed() {
    let host = start(
        &[("a.txt", "a\n"), ("b.txt", "b\n"), ("c.txt", "c\n")],
        |t| t,
    )
    .await;
    let store = host.store.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut sdk = GuestSdk::new(Counting {
        inner: ChannelTransport(host.sender.clone()),
        calls: calls.clone(),
    });
    let count = move || calls.load(Ordering::SeqCst);

    let (mut tree, mut baseline, mut sdk, count) = tokio::task::spawn_blocking(move || {
        let mut tree = MemTree::default();
        let mut baseline = pull(&mut sdk, &mut tree, "").expect("pull");
        assert_eq!(count(), 4, "a first pull lists and reads every file");
        tree.put("a.txt", "a2\n");
        let first = push(&mut sdk, &tree, &mut baseline).expect("push");
        assert_eq!(first.updated, ["a.txt"]);
        let before = count();
        let second = push(&mut sdk, &tree, &mut baseline).expect("push again");
        assert_eq!(second, PushReport::default());
        assert_eq!(count(), before, "the baseline moved, so nothing is sent");
        assert_eq!(
            Baseline::decode(&baseline.encode()).expect("decode"),
            baseline
        );
        (tree, baseline, sdk, count)
    })
    .await
    .expect("guest");

    // A human edits one file and deletes another; the guest's branch is rebased onto it.
    store
        .dispatch_human(
            "human",
            VfsAction::WriteFile {
                path: "b.txt".into(),
                content: "b-human\n".into(),
                base_hash: Some(penumbra_vfs::content_hash("b\n")),
            },
        )
        .await
        .expect("human edit");
    store
        .dispatch_human(
            "human",
            VfsAction::DeleteFile {
                path: "c.txt".into(),
                base_hash: penumbra_vfs::content_hash("c\n"),
            },
        )
        .await
        .expect("human delete");

    let (tree, report) = tokio::task::spawn_blocking(move || {
        let before = count();
        let report = sync(&mut sdk, &mut tree, &mut baseline).expect("sync");
        assert_eq!(count() - before, 2, "one listing and one read");
        let again = sync(&mut sdk, &mut tree, &mut baseline).expect("sync again");
        assert_eq!(again.fetched.len() + again.removed.len(), 0);
        assert_eq!(again.unchanged, 2);
        (tree, report)
    })
    .await
    .expect("guest");
    assert_eq!(report.fetched, ["b.txt"]);
    assert_eq!(report.removed, ["c.txt"]);
    assert_eq!(report.unchanged, 1, "a.txt: the guest's own accepted edit");
    assert_eq!(report.kept_local.len(), 0);
    assert_eq!(tree.text("a.txt"), Some("a2\n"));
    assert_eq!(tree.text("b.txt"), Some("b-human\n"));
    assert_eq!(tree.text("c.txt"), None);
    host.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "uses threads and the store runtime")]
async fn a_file_changed_on_both_sides_is_kept_by_sync_and_merged_by_the_next_push() {
    let text = "l1\nl2\nl3\nl4\nl5\n";
    let host = start(&[("doc.txt", text)], |t| t).await;
    let store = host.store.clone();
    let mut sdk = host.sdk();
    let (mut tree, mut baseline, mut sdk) = tokio::task::spawn_blocking(move || {
        let mut tree = MemTree::default();
        let baseline = pull(&mut sdk, &mut tree, "").expect("pull");
        tree.put("doc.txt", &text.replace("l5", "L5-guest"));
        (tree, baseline, sdk)
    })
    .await
    .expect("guest");
    store
        .dispatch_human(
            "human",
            VfsAction::WriteFile {
                path: "doc.txt".into(),
                content: text.replace("l1", "L1-human"),
                base_hash: Some(penumbra_vfs::content_hash(text)),
            },
        )
        .await
        .expect("human edit");

    let tree = tokio::task::spawn_blocking(move || {
        let synced = sync(&mut sdk, &mut tree, &mut baseline).expect("sync");
        assert_eq!(synced.kept_local, ["doc.txt"]);
        assert_eq!(
            tree.text("doc.txt"),
            Some("l1\nl2\nl3\nl4\nL5-guest\n"),
            "the guest's edit is not overwritten"
        );
        let report = push(&mut sdk, &tree, &mut baseline).expect("push");
        assert_eq!(report.updated, ["doc.txt"], "{report:?}");
        // The host merged it; the next sync brings the merged file back.
        let synced = sync(&mut sdk, &mut tree, &mut baseline).expect("sync");
        assert_eq!(synced.fetched, ["doc.txt"]);
        tree
    })
    .await
    .expect("guest");
    assert_eq!(
        tree.text("doc.txt"),
        Some("L1-human\nl2\nl3\nl4\nL5-guest\n")
    );
    host.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "uses threads and the store runtime")]
async fn oversized_files_and_files_outside_the_prefix_are_not_sent() {
    let host = start(&[("a/x.txt", "x\n")], |t| t).await;
    let mut sdk = host.sdk();
    let report = tokio::task::spawn_blocking(move || {
        let mut tree = MemTree::default();
        let mut baseline = pull(&mut sdk, &mut tree, "a/").expect("pull");
        let huge = vec![b'z'; usize::try_from(MAX_FILE_BYTES).expect("fits") + 1];
        tree.write("a/huge.txt", &huge).expect("write");
        tree.put("b/outside.txt", "o\n");
        push(&mut sdk, &tree, &mut baseline).expect("push")
    })
    .await
    .expect("guest");
    let codes: Vec<(&str, i32)> = report
        .rejected
        .iter()
        .map(|r| (r.path.as_str(), r.code))
        .collect();
    assert_eq!(
        codes,
        [
            ("a/huge.txt", SYNC_RC_FILE_TOO_LARGE),
            ("b/outside.txt", SYNC_RC_OUTSIDE_PREFIX)
        ]
    );
    assert_eq!(host.finish().await, None, "nothing was sent");
}

#[test]
fn the_local_hash_is_the_hosts_blob_hash() {
    for bytes in [&b""[..], b"text\n", &[0, 255, 128, 7]] {
        assert_eq!(content_hash(bytes), penumbra_vfs::blob_hash(bytes));
    }
}

#[test]
fn a_saved_baseline_round_trips_and_a_bad_one_is_refused() {
    let empty = Baseline::empty("src/");
    let decoded = Baseline::decode(&empty.encode()).expect("decode");
    assert_eq!(decoded, empty);
    assert_eq!(decoded.prefix(), "src/");

    let hash = penumbra_vfs::blob_hash(b"x");
    for bad in [
        "not json".to_string(),
        r#"{"version":2,"prefix":"","files":{}}"#.to_string(),
        r#"{"version":1,"files":{}}"#.to_string(),
        format!(r#"{{"version":1,"prefix":"","files":{{"../x":"{hash}"}}}}"#),
        r#"{"version":1,"prefix":"","files":{"x":"not-a-hash"}}"#.to_string(),
    ] {
        assert!(
            matches!(Baseline::decode(&bad), Err(WorkspaceError::BadBaseline(_))),
            "{bad}"
        );
    }
    let good = format!(r#"{{"version":1,"prefix":"","files":{{"x":"{hash}"}}}}"#);
    let baseline = Baseline::decode(&good).expect("decode");
    assert_eq!(baseline.hash("x"), Some(hash.as_str()));
}

/// A host whose listing names one file and whose read returns `read` for it. The fake answers
/// every call with the same value, so that value carries the fields of both replies.
fn tampered_host(read: &serde_json::Value) -> GuestSdk<FixedOutcome> {
    let mut value = read.clone();
    value["files"] = serde_json::json!([{ "path": "a.txt", "hash": read["hash"], "bytes": 1 }]);
    let outcome = serde_json::json!({ "ReadOnly": { "revision": 1, "value": value } });
    GuestSdk::new(FixedOutcome(outcome.to_string()))
}

#[test]
fn content_that_does_not_match_its_hash_or_encoding_is_refused() {
    let hash = penumbra_vfs::blob_hash(b"original");
    for read in [
        serde_json::json!({ "path": "a.txt", "hash": hash, "content": "tampered" }),
        serde_json::json!({ "path": "a.txt", "hash": hash, "encoding": "base64", "content_base64": "!!" }),
        serde_json::json!({ "path": "a.txt", "hash": hash, "encoding": "rot13", "content": "original" }),
    ] {
        let mut sdk = tampered_host(&read);
        let mut tree = MemTree::default();
        let err = pull(&mut sdk, &mut tree, "").expect_err("refused");
        assert!(
            matches!(err, WorkspaceError::BadReply(_)),
            "{read}: {err:?}"
        );
        assert!(tree.0.is_empty(), "nothing was written for {read}");
    }
    // The same fake with honest content is accepted.
    let honest = serde_json::json!({ "path": "a.txt", "hash": hash, "content": "original" });
    let mut tree = MemTree::default();
    pull(&mut tampered_host(&honest), &mut tree, "").expect("pull");
    assert_eq!(tree.text("a.txt"), Some("original"));
}
