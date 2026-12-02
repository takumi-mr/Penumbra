//! VFS インメモリ `CoW` オーバーレイのランタイム統合テスト（ADR-0028）。
//! `OsCoreStore<VfsDomain>` 上での `ShadowBranch` 隔離・自動リベース時の3方向マージ・承認ゲート・
//! 実ディスクへの読み込み/書き出し・サンドボックス境界（パストラバーサル・シンボリックリンク）を検証する。
//! tokio ランタイムと実ファイルシステムを使用するため Miri では実行しない。

use penumbra_capability::CapabilityToken;
use penumbra_capability::attestation::{ApprovalSigner, DeviceRegistry};
use penumbra_capability::storage::TreeStorage;
use penumbra_capability::{CapabilityAuthority, CapabilityManifest, SideEffectLevel};
use penumbra_core::BranchId;
use penumbra_core::runtime_model::{DispatchOutcome, StoreError, StoreEvent};
use penumbra_hal::signer::SoftwareSigner;
use penumbra_hal::storage::HostDirectoryStorage;
use penumbra_store::{OsCoreStore, StoreConfig, StoreHandle};
use penumbra_vfs::{NO_STORAGE_GRANTED, VfsAction, VfsContext, VfsDomain, content_hash};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio::time::{Duration, timeout};

const BASE: &str = "line1\nline2\nline3\nline4\nline5\n";

/// テスト終了時に削除される一時ディレクトリ。
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("penumbra-vfs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(std::fs::canonicalize(&dir).expect("canonicalize temp dir"))
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn root(&self) -> String {
        self.0.to_string_lossy().to_string()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Harness {
    store: StoreHandle<VfsDomain>,
    handle: JoinHandle<()>,
    token: CapabilityToken,
    events: broadcast::Receiver<StoreEvent>,
    /// 承認者 `human` の署名デバイス（ADR-0041）。
    signer: SoftwareSigner,
}

impl Harness {
    /// OS の一時ディレクトリ配下へのストレージ Capability を渡して起動する。
    fn boot() -> Self {
        let storage = HostDirectoryStorage::new(std::env::temp_dir()).expect("grant temp dir");
        Self::boot_with(VfsContext::with_storage(Arc::new(storage)))
    }

    fn boot_with(context: VfsContext) -> Self {
        let auth = Arc::new(CapabilityAuthority::new_ephemeral(
            "kernel",
            penumbra_hal::env::system(),
        ));
        let signer = SoftwareSigner::generate().expect("software signer");
        let mut approval_devices = DeviceRegistry::new();
        approval_devices
            .register_signer("human", &signer)
            .expect("register signer");
        let (store, handle) = OsCoreStore::<VfsDomain>::spawn_with_context(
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
            task_name: "VFS test".to_string(),
            justification: "exercise the VFS overlay".to_string(),
            requested_subject: "vfs-agent".to_string(),
            requested_actions: ["*"].into_iter().map(String::from).collect(),
            resource_prefix: "/vfs".to_string(),
            max_side_effect: SideEffectLevel::Irreversible,
            ttl_ms: 60_000,
            max_effect_budget: 100,
        });
        let events = store.subscribe_events();
        Self {
            store,
            handle,
            token,
            events,
            signer,
        }
    }

    async fn human(&self, action: VfsAction) -> Result<DispatchOutcome<VfsDomain>, StoreError> {
        self.store.dispatch_human("human", action).await
    }

    async fn agent(
        &self,
        branch: Option<BranchId>,
        action: VfsAction,
    ) -> Result<DispatchOutcome<VfsDomain>, StoreError> {
        self.store
            .dispatch_agent("vfs-agent", self.token.clone(), branch, action)
            .await
    }

    async fn wait_event<F: FnMut(&StoreEvent) -> bool>(&mut self, mut pred: F) -> StoreEvent {
        timeout(Duration::from_secs(5), async {
            loop {
                match self.events.recv().await {
                    Ok(ev) if pred(&ev) => return ev,
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => panic!("events closed"),
                }
            }
        })
        .await
        .expect("expected store event within timeout")
    }

    async fn shutdown(self) {
        self.store.shutdown().await;
        let _ = self.handle.await;
    }
}

fn write(path: &str, content: &str, base_hash: Option<String>) -> VfsAction {
    VfsAction::WriteFile {
        path: path.to_string(),
        content: content.to_string(),
        base_hash,
    }
}

fn branch_of(outcome: &DispatchOutcome<VfsDomain>) -> BranchId {
    match outcome {
        DispatchOutcome::IsolatedInShadow { branch_id, .. }
        | DispatchOutcome::AwaitingApproval { branch_id, .. } => *branch_id,
        other => panic!("expected a shadow branch, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(miri, ignore = "requires tokio runtime unsupported under Miri")]
async fn concurrent_human_edit_is_three_way_merged_into_ai_branch_on_rebase() {
    let h = Harness::boot();
    h.human(write("src/a.txt", BASE, None)).await.unwrap();
    let base_hash = content_hash(BASE);

    // AI は line5 を編集（ShadowBranch に隔離、Main は無傷）
    let out = h
        .agent(
            None,
            write(
                "src/a.txt",
                &BASE.replace("line5", "LINE5-ai"),
                Some(base_hash.clone()),
            ),
        )
        .await
        .unwrap();
    let branch = branch_of(&out);
    assert_eq!(
        h.store.snapshot().main_state.content("src/a.txt"),
        Some(BASE)
    );

    // 人間が並行して line1 を編集 -> 自動リベースで3方向マージ
    h.human(write(
        "src/a.txt",
        &BASE.replace("line1", "LINE1-human"),
        Some(base_hash),
    ))
    .await
    .unwrap();
    let snap = h.store.snapshot();
    let rebased = snap.shadow_branches.get(&branch).expect("branch survives");
    let merged = "LINE1-human\nline2\nline3\nline4\nLINE5-ai\n";
    assert_eq!(rebased.draft_state.content("src/a.txt"), Some(merged));
    assert_eq!(rebased.base_revision, snap.revision);

    // 承認で Main へ原子的にコミット
    h.store.approve_branch("human", branch, None).await.unwrap();
    assert_eq!(
        h.store.snapshot().main_state.content("src/a.txt"),
        Some(merged)
    );
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(miri, ignore = "requires tokio runtime unsupported under Miri")]
async fn overlapping_human_edit_conflicts_and_discards_ai_branch() {
    let mut h = Harness::boot();
    h.human(write("src/a.txt", BASE, None)).await.unwrap();
    let base_hash = content_hash(BASE);
    let branch = branch_of(
        &h.agent(
            None,
            write(
                "src/a.txt",
                &BASE.replace("line3", "ai"),
                Some(base_hash.clone()),
            ),
        )
        .await
        .unwrap(),
    );

    h.human(write(
        "src/a.txt",
        &BASE.replace("line3", "human"),
        Some(base_hash),
    ))
    .await
    .unwrap();

    assert!(!h.store.snapshot().shadow_branches.contains_key(&branch));
    let ev = h
        .wait_event(
            |e| matches!(e, StoreEvent::BranchConflicted { branch_id, .. } if *branch_id == branch),
        )
        .await;
    if let StoreEvent::BranchConflicted { reason, .. } = ev {
        assert!(reason.contains("merge conflict"), "{reason}");
    }
    // 人間の編集だけが Main に残る
    assert_eq!(
        h.store.snapshot().main_state.content("src/a.txt"),
        Some(BASE.replace("line3", "human").as_str())
    );
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    miri,
    ignore = "requires tokio runtime and filesystem unsupported under Miri"
)]
async fn mount_edit_and_commit_to_disk_requires_human_approval() {
    let mut h = Harness::boot();
    let dir = TempDir::new();
    std::fs::write(dir.path().join("a.txt"), BASE).unwrap();
    std::fs::create_dir_all(dir.path().join("sub")).unwrap();
    std::fs::write(dir.path().join("sub/b.txt"), "B\n").unwrap();
    std::fs::write(dir.path().join("sub/gone.txt"), "G\n").unwrap();
    std::fs::write(dir.path().join("binary.dat"), [0xff_u8, 0xfe, 0x00]).unwrap();

    // AI からの Mount は承認待ちで凍結され、実行されない
    let out = h
        .agent(None, VfsAction::Mount { root: dir.root() })
        .await
        .unwrap();
    assert!(matches!(out, DispatchOutcome::AwaitingApproval { .. }));
    h.store
        .reject_branch("human", branch_of(&out))
        .await
        .unwrap();
    assert!(!h.store.snapshot().main_computed.mounted);

    // 人間の Mount は即座に読み込み Effect を起動
    let DispatchOutcome::CommittedToMain {
        dispatched_effect: Some(load_id),
        ..
    } = h
        .human(VfsAction::Mount { root: dir.root() })
        .await
        .unwrap()
    else {
        panic!("human mount must dispatch a load effect");
    };
    h.wait_event(
        |e| matches!(e, StoreEvent::EffectCompleted { effect_id, .. } if *effect_id == load_id),
    )
    .await;
    let snap = h.store.snapshot();
    assert!(snap.main_computed.mounted);
    assert_eq!(snap.main_computed.file_count, 4, "binary file is loaded");
    // 読み込み結果でツリーが変わったので、System のコミットが封印される（ADR-0081）
    let head = snap.main_state.history.head_commit().expect("mount commit");
    assert_eq!(head.origin, penumbra_core::history::CommitOrigin::System);
    assert_eq!(head.root_tree, snap.main_state.root_tree);
    assert!(!snap.main_computed.has_uncommitted_changes);
    assert_eq!(
        snap.main_state.content_bytes("binary.dat"),
        Some(&[0xff_u8, 0xfe, 0x00][..])
    );
    assert_eq!(snap.main_state.content("binary.dat"), None);
    assert_eq!(snap.main_state.content("sub/b.txt"), Some("B\n"));
    assert_eq!(snap.main_computed.pending_disk_changes, 0);

    // AI が編集・新規作成・削除し、ディスクへのコミットを要求 -> 承認待ちで凍結
    let branch = branch_of(
        &h.agent(
            None,
            write("a.txt", "rewritten\n", Some(content_hash(BASE))),
        )
        .await
        .unwrap(),
    );
    h.agent(Some(branch), write("sub/new.txt", "N\n", None))
        .await
        .unwrap();
    h.agent(
        Some(branch),
        VfsAction::DeleteFile {
            path: "sub/gone.txt".into(),
            base_hash: content_hash("G\n"),
        },
    )
    .await
    .unwrap();
    let out = h
        .agent(Some(branch), VfsAction::CommitToDisk {})
        .await
        .unwrap();
    assert!(matches!(out, DispatchOutcome::AwaitingApproval { .. }));
    // 承認前はディスクも Main も変更されていない
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        BASE
    );
    assert!(dir.path().join("sub/gone.txt").exists());
    assert!(!dir.path().join("sub/new.txt").exists());

    // 署名なしの承認はディスクへの書き出し（Irreversible）をコミットできない
    assert!(matches!(
        h.store.approve_branch("human", branch, None).await,
        Err(StoreError::AttestationRequired(b)) if b == branch
    ));

    // 承認者の署名付きで承認 -> Main へコミット後、書き出し Effect が実行される
    let DispatchOutcome::Approved {
        dispatched_effect: Some(flush_id),
        ..
    } = h
        .store
        .approve_branch_with_signer("human", branch, None, &h.signer as &dyn ApprovalSigner)
        .await
        .unwrap()
    else {
        panic!("approval must dispatch the flush effect");
    };
    h.wait_event(
        |e| matches!(e, StoreEvent::EffectCompleted { effect_id, .. } if *effect_id == flush_id),
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "rewritten\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("sub/new.txt")).unwrap(),
        "N\n"
    );
    assert!(!dir.path().join("sub/gone.txt").exists());
    assert_eq!(h.store.snapshot().main_computed.pending_disk_changes, 0);
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    miri,
    ignore = "requires tokio runtime and filesystem unsupported under Miri"
)]
async fn path_traversal_and_symlink_escape_are_rejected() {
    let mut h = Harness::boot();

    // パストラバーサル・絶対パスは guard で拒否
    for bad in ["../escape.txt", "/etc/passwd", "a/../../b", "C:/x"] {
        let err = h.agent(None, write(bad, "x", None)).await.unwrap_err();
        assert!(matches!(err, StoreError::GuardFailed(_)), "{bad}: {err}");
    }
    // 相対パスの mount も拒否
    assert!(matches!(
        h.human(VfsAction::Mount {
            root: "relative".into()
        })
        .await,
        Err(StoreError::GuardFailed(_))
    ));

    // シンボリックリンク経由でマウントルート外へ書き出せない
    let dir = TempDir::new();
    let outside = TempDir::new();
    let link = dir.path().join("link");
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(outside.path(), &link).is_ok();
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_dir(outside.path(), &link).is_ok();
    if !linked {
        eprintln!("skipping symlink escape check: symlinks are not permitted here");
        h.shutdown().await;
        return;
    }

    let DispatchOutcome::CommittedToMain {
        dispatched_effect: Some(load_id),
        ..
    } = h
        .human(VfsAction::Mount { root: dir.root() })
        .await
        .unwrap()
    else {
        panic!("mount must dispatch");
    };
    h.wait_event(
        |e| matches!(e, StoreEvent::EffectCompleted { effect_id, .. } if *effect_id == load_id),
    )
    .await;
    // マウント時、リンク先の中身は読み込まれない
    assert_eq!(h.store.snapshot().main_computed.file_count, 0);

    h.human(write("link/pwned.txt", "x", None)).await.unwrap();
    let DispatchOutcome::CommittedToMain {
        dispatched_effect: Some(flush_id),
        ..
    } = h.human(VfsAction::CommitToDisk {}).await.unwrap()
    else {
        panic!("commit must dispatch");
    };
    let ev = h
        .wait_event(
            |e| matches!(e, StoreEvent::EffectFailed { effect_id, .. } if *effect_id == flush_id),
        )
        .await;
    if let StoreEvent::EffectFailed { error, .. } = ev {
        assert!(error.contains("symbolic link"), "{error}");
    }
    assert!(!outside.path().join("pwned.txt").exists());
    // 失敗した書き出しは未反映として残る
    assert_eq!(h.store.snapshot().main_computed.pending_disk_changes, 1);
    h.shutdown().await;
}

/// 人間の `Mount` を流し、その読み込み Effect の失敗メッセージを返す。
async fn failed_mount_error(h: &mut Harness, root: String) -> String {
    let DispatchOutcome::CommittedToMain {
        dispatched_effect: Some(load_id),
        ..
    } = h
        .human(VfsAction::Mount { root })
        .await
        .expect("mount is accepted")
    else {
        panic!("mount must dispatch");
    };
    match h
        .wait_event(|e| {
            matches!(e,
                StoreEvent::EffectFailed { effect_id, .. }
                | StoreEvent::EffectCompleted { effect_id, .. } if *effect_id == load_id)
        })
        .await
    {
        StoreEvent::EffectFailed { error, .. } => error,
        other => panic!("mount must fail, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    miri,
    ignore = "requires tokio runtime and filesystem unsupported under Miri"
)]
async fn disk_effects_fail_without_a_storage_capability() {
    // ストレージを渡さずに起動した VFS はディスクに触れない（ADR-0049）
    let mut h = Harness::boot_with(VfsContext::default());
    let dir = TempDir::new();
    std::fs::write(dir.path().join("a.txt"), BASE).unwrap();

    let error = failed_mount_error(&mut h, dir.root()).await;
    assert!(error.contains(NO_STORAGE_GRANTED), "{error}");
    assert_eq!(h.store.snapshot().main_computed.file_count, 0);

    // マウントが成立しないので、書き出しはそもそも guard で拒否される
    h.human(write("new.txt", "x", None)).await.unwrap();
    assert!(matches!(
        h.human(VfsAction::CommitToDisk {}).await,
        Err(StoreError::GuardFailed(_))
    ));
    assert!(!dir.path().join("new.txt").exists());
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    miri,
    ignore = "requires tokio runtime and filesystem unsupported under Miri"
)]
async fn mount_outside_the_granted_directory_is_rejected() {
    let granted = TempDir::new();
    let other = TempDir::new();
    std::fs::write(other.path().join("secret.txt"), "s\n").unwrap();
    let storage: Arc<dyn TreeStorage> =
        Arc::new(HostDirectoryStorage::new(granted.path()).expect("grant dir"));
    let mut h = Harness::boot_with(VfsContext::with_storage(storage));

    let error = failed_mount_error(&mut h, other.root()).await;
    assert!(error.contains("outside the granted"), "{error}");
    assert_eq!(h.store.snapshot().main_computed.file_count, 0);
    h.shutdown().await;
}
