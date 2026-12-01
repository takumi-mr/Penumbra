//! エッジ（プライマリ）とクラウド（レプリカ）を QUIC で結んだ同期（ADR-0045）。
//! ループバック上で 2 ノードを起動する。tokio と ring（暗号）を使うため Miri 非対象。

use penumbra_capability::attestation::DeviceRegistry;
use penumbra_capability::{
    CapabilityAuthority, CapabilityManifest, CapabilityToken, SideEffectLevel,
};
use penumbra_core::replication::StoreRole;
use penumbra_core::runtime_model::{BranchId, StoreError};
use penumbra_demo::{WorkspaceAction, WorkspaceDomain};
use penumbra_hal::signer::SoftwareSigner;
use penumbra_hal_net::HostNetwork;
use penumbra_store::{OsCoreStore, StoreConfig, StoreHandle};
use penumbra_sync::{CloudListener, CloudSession, EdgeSync, NodeIdentity, SyncConfig, SyncError};
use penumbra_transport::quic::DatagramNetwork;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{Instant, sleep, timeout};

const LOOPBACK: &str = "127.0.0.1:0";

fn loopback() -> SocketAddr {
    LOOPBACK.parse().expect("addr")
}

/// ホストのネットワーク（ADR-0050）。
fn host() -> Arc<dyn DatagramNetwork> {
    Arc::new(HostNetwork)
}

struct Nodes {
    authority: Arc<CapabilityAuthority>,
    signer: SoftwareSigner,
    edge_store: StoreHandle<WorkspaceDomain>,
    cloud_store: StoreHandle<WorkspaceDomain>,
    edge: EdgeSync,
    cloud: CloudSession<WorkspaceDomain>,
    _listener: CloudListener,
}

fn primary(
    authority: &Arc<CapabilityAuthority>,
    signer: &SoftwareSigner,
) -> StoreHandle<WorkspaceDomain> {
    let mut approval_devices = DeviceRegistry::new();
    approval_devices
        .register_signer("alice", signer)
        .expect("register");
    OsCoreStore::<WorkspaceDomain>::spawn_with_config(
        authority.clone(),
        1,
        64,
        StoreConfig {
            approval_devices,
            ..StoreConfig::default()
        },
    )
    .0
}

fn replica() -> StoreHandle<WorkspaceDomain> {
    OsCoreStore::<WorkspaceDomain>::spawn_with_config(
        Arc::new(CapabilityAuthority::new_ephemeral(
            "cloud",
            penumbra_hal::env::system(),
        )),
        2,
        64,
        StoreConfig {
            role: StoreRole::Replica,
            ..StoreConfig::default()
        },
    )
    .0
}

/// 既に `edge_store` に履歴がある状態でクラウドと接続する。
async fn connect(
    authority: Arc<CapabilityAuthority>,
    signer: SoftwareSigner,
    edge_store: StoreHandle<WorkspaceDomain>,
) -> Nodes {
    let edge_id = NodeIdentity::generate().expect("edge identity");
    let cloud_id = NodeIdentity::generate().expect("cloud identity");
    let listener = CloudListener::bind(
        &HostNetwork,
        loopback(),
        &SyncConfig::new(cloud_id.clone(), edge_id.fingerprint()),
    )
    .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let cloud_store = replica();

    let edge_config = SyncConfig::new(edge_id, cloud_id.fingerprint());
    let (edge, cloud) = tokio::join!(
        EdgeSync::connect(host(), loopback(), addr, &edge_config, edge_store.clone()),
        listener.accept(cloud_store.clone()),
    );
    let (edge, cloud) = (edge.expect("edge connects"), cloud.expect("cloud accepts"));
    timeout(Duration::from_secs(5), cloud.wait_until_synced())
        .await
        .expect("initial snapshot within 5 s")
        .expect("synced");
    Nodes {
        authority,
        signer,
        edge_store,
        cloud_store,
        edge,
        cloud,
        _listener: listener,
    }
}

async fn boot() -> Nodes {
    let authority = Arc::new(CapabilityAuthority::new_ephemeral(
        "edge",
        penumbra_hal::env::system(),
    ));
    let signer = SoftwareSigner::generate().expect("signer");
    let edge_store = primary(&authority, &signer);
    connect(authority, signer, edge_store).await
}

/// クラウドのレプリカがエッジと同じリビジョン・状態になるまで待つ。
async fn converged(nodes: &Nodes) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (e, c) = (nodes.edge_store.snapshot(), nodes.cloud_store.snapshot());
        if e.revision == c.revision
            && serde_json::to_value(&e.main_state).expect("edge")
                == serde_json::to_value(&c.main_state).expect("cloud")
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "replica did not converge: edge {:?}, cloud {:?}",
            e.revision,
            c.revision
        );
        sleep(Duration::from_millis(20)).await;
    }
}

fn add_task(id: &str) -> WorkspaceAction {
    WorkspaceAction::AddTask {
        id: id.to_string(),
        title: format!("task {id}"),
        priority: 1,
    }
}

fn agent_token(authority: &CapabilityAuthority, max: SideEffectLevel) -> CapabilityToken {
    authority.approve_manifest(&CapabilityManifest {
        task_name: "cloud agent".to_string(),
        justification: "offloaded planning".to_string(),
        requested_subject: "cloud-ai".to_string(),
        requested_actions: ["workspace.add_task", "workspace.publish_release"]
            .into_iter()
            .map(String::from)
            .collect(),
        resource_prefix: "/workspace".to_string(),
        max_side_effect: max,
        ttl_ms: 60_000,
        max_effect_budget: 20,
    })
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires QUIC sockets and ring")]
async fn replica_starts_from_a_snapshot_then_follows_the_log() {
    let authority = Arc::new(CapabilityAuthority::new_ephemeral(
        "edge",
        penumbra_hal::env::system(),
    ));
    let signer = SoftwareSigner::generate().expect("signer");
    let edge_store = primary(&authority, &signer);
    // 接続前の履歴はスナップショットで届く
    for id in ["T-1", "T-2"] {
        edge_store
            .dispatch_human("alice", add_task(id))
            .await
            .expect("human");
    }
    let nodes = connect(authority, signer, edge_store).await;
    converged(&nodes).await;
    assert!(
        nodes
            .cloud_store
            .snapshot()
            .main_state
            .tasks
            .contains_key("T-2")
    );

    // 接続後の変更は Stream 0 の複製ログで届く
    for id in ["T-3", "T-4", "T-5"] {
        nodes
            .edge_store
            .dispatch_human("alice", add_task(id))
            .await
            .expect("human");
    }
    converged(&nodes).await;
    assert_eq!(nodes.cloud_store.snapshot().revision.0, 5);
    nodes.cloud.close().await;
    nodes.edge.close().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires QUIC sockets and ring")]
async fn cloud_agents_act_on_the_edge_only_within_their_token() {
    let nodes = boot().await;
    let mut updates = nodes.cloud.subscribe_branch_updates();
    let token = agent_token(&nodes.authority, SideEffectLevel::Irreversible);

    // 1. クラウド AI の操作はエッジの ShadowBranch に隔離される
    let outcome = nodes
        .cloud
        .dispatch_agent("cloud-ai", &token, None, &add_task("AI-1"))
        .await
        .expect("agent action accepted by the edge");
    let branch_id: BranchId =
        serde_json::from_value(outcome["IsolatedInShadow"]["branch_id"].clone())
            .expect("isolated in a shadow branch");
    assert!(
        nodes
            .edge_store
            .snapshot()
            .shadow_branches
            .contains_key(&branch_id)
    );
    let update = timeout(Duration::from_secs(5), updates.recv())
        .await
        .expect("branch update within 5 s")
        .expect("update");
    assert_eq!(update.kind, "shadow_updated");
    assert_eq!(update.branch_id, branch_id.0.to_string());
    assert!(
        !nodes
            .cloud_store
            .snapshot()
            .main_state
            .tasks
            .contains_key("AI-1")
    );

    // 2. 人間がエッジで承認すると、Main の変更が複製でクラウドへ届く
    nodes
        .edge_store
        .approve_branch("alice", branch_id, None)
        .await
        .expect("approve on the edge");
    converged(&nodes).await;
    assert!(
        nodes
            .cloud_store
            .snapshot()
            .main_state
            .tasks
            .contains_key("AI-1")
    );

    // 3. エッジが発行していないトークンは拒否される
    let forged = agent_token(
        &CapabilityAuthority::new_ephemeral("attacker", penumbra_hal::env::system()),
        SideEffectLevel::Irreversible,
    );
    let err = nodes
        .cloud
        .dispatch_agent("cloud-ai", &forged, None, &add_task("EVIL"))
        .await
        .expect_err("forged token");
    assert!(
        matches!(&err, SyncError::Remote(reason) if reason.contains("capability")),
        "{err}"
    );

    // 4. トークンの範囲外（Reversible までのトークンで不可逆操作）も拒否される
    let reversible = agent_token(&nodes.authority, SideEffectLevel::Reversible);
    for (i, id) in ["T-1", "T-2"].iter().enumerate() {
        nodes
            .edge_store
            .dispatch_human("alice", add_task(id))
            .await
            .expect("human");
        nodes
            .edge_store
            .dispatch_human(
                "alice",
                WorkspaceAction::ToggleTask {
                    id: (*id).to_string(),
                    completed: true,
                },
            )
            .await
            .expect("human");
        let _ = i;
    }
    nodes
        .edge_store
        .dispatch_human(
            "alice",
            WorkspaceAction::SetReleaseNote {
                note: "ready".to_string(),
            },
        )
        .await
        .expect("human");
    let publish = WorkspaceAction::PublishRelease {
        version: "1.0.0".to_string(),
        target_endpoint: "https://release.penumbra.local".to_string(),
    };
    assert!(matches!(
        nodes
            .cloud
            .dispatch_agent("cloud-ai", &reversible, None, &publish)
            .await,
        Err(SyncError::Remote(_))
    ));

    // 5. 不可逆操作はエッジで承認待ちになり、エッジの署名なしでは実行されない
    let outcome = nodes
        .cloud
        .dispatch_agent("cloud-ai", &token, None, &publish)
        .await
        .expect("publish request");
    let publish_branch: BranchId =
        serde_json::from_value(outcome["AwaitingApproval"]["branch_id"].clone())
            .expect("awaiting approval");
    assert!(matches!(
        nodes
            .edge_store
            .approve_branch("alice", publish_branch, None)
            .await,
        Err(StoreError::AttestationRequired(_))
    ));
    nodes
        .edge_store
        .approve_branch_with_signer("alice", publish_branch, None, &nodes.signer)
        .await
        .expect("signed approval on the edge");
    // Effect はエッジで実行され、その結果も複製される
    let deadline = Instant::now() + Duration::from_secs(5);
    while nodes
        .cloud_store
        .snapshot()
        .main_state
        .published_releases
        .is_empty()
    {
        assert!(Instant::now() < deadline, "effect result did not replicate");
        sleep(Duration::from_millis(20)).await;
    }
    converged(&nodes).await;
    assert_eq!(
        nodes
            .cloud_store
            .snapshot()
            .main_state
            .published_releases
            .len(),
        1
    );
    nodes.cloud.close().await;
    nodes.edge.close().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires QUIC sockets and ring")]
async fn edge_refuses_a_cloud_with_an_unpinned_certificate() {
    let edge_id = NodeIdentity::generate().expect("edge");
    let cloud_id = NodeIdentity::generate().expect("cloud");
    let impostor = NodeIdentity::generate().expect("impostor");
    // 偽のクラウド：正しいエッジを受け入れる設定だが、証明書がピン留めと違う
    let listener = CloudListener::bind(
        &HostNetwork,
        loopback(),
        &SyncConfig::new(impostor, edge_id.fingerprint()),
    )
    .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let edge_store = primary(
        &Arc::new(CapabilityAuthority::new_ephemeral(
            "edge",
            penumbra_hal::env::system(),
        )),
        &SoftwareSigner::generate().expect("signer"),
    );
    let accept = tokio::spawn(async move { listener.accept(replica()).await.map(|_| ()) });
    let err = EdgeSync::connect(
        host(),
        loopback(),
        addr,
        &SyncConfig::new(edge_id, cloud_id.fingerprint()),
        edge_store,
    )
    .await
    .expect_err("pinned fingerprint mismatch");
    assert!(matches!(err, SyncError::Connection(_)), "{err}");
    accept.abort();
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires QUIC sockets and ring")]
async fn cloud_refuses_an_edge_with_an_unpinned_certificate() {
    let edge_id = NodeIdentity::generate().expect("edge");
    let cloud_id = NodeIdentity::generate().expect("cloud");
    let impostor = NodeIdentity::generate().expect("impostor");
    let listener = CloudListener::bind(
        &HostNetwork,
        loopback(),
        &SyncConfig::new(cloud_id.clone(), edge_id.fingerprint()),
    )
    .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let cloud_store = replica();
    // 偽のエッジ：クラウドは正しくピン留めしているが、クライアント証明書が違う
    let impostor_config = SyncConfig::new(impostor, cloud_id.fingerprint());
    let impostor_store = primary(
        &Arc::new(CapabilityAuthority::new_ephemeral(
            "edge",
            penumbra_hal::env::system(),
        )),
        &SoftwareSigner::generate().expect("signer"),
    );
    let (edge, cloud) = tokio::join!(
        timeout(
            Duration::from_secs(5),
            EdgeSync::connect(host(), loopback(), addr, &impostor_config, impostor_store),
        ),
        timeout(Duration::from_secs(5), listener.accept(cloud_store.clone())),
    );
    assert!(
        matches!(cloud, Ok(Err(_))),
        "the cloud must reject the impostor"
    );
    // TLS 1.3 ではクライアントのハンドシェイクがサーバーの検証より先に完了するため、
    // エッジ側の connect は成功しうる。その場合もクラウドが直ちに接続を閉じる。
    match edge.expect("impostor connect must not hang") {
        Ok(edge) => {
            let reason = timeout(Duration::from_secs(5), edge.closed())
                .await
                .expect("the cloud closes the impostor's connection");
            assert!(matches!(reason, SyncError::Connection(_)), "{reason}");
        }
        Err(err) => assert!(matches!(err, SyncError::Connection(_)), "{err}"),
    }
    assert_eq!(cloud_store.snapshot().revision.0, 0);
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires QUIC sockets and ring")]
async fn session_survives_an_address_change_via_quic_migration() {
    let nodes = boot().await;
    let before = nodes.cloud.edge_address();

    // 回線の切り替え：エッジの UDP ソケットを新しいものに差し替える
    nodes.edge.rebind(loopback()).expect("rebind");
    let new_port = nodes.edge.local_addr().expect("addr").port();
    assert_ne!(new_port, before.port());

    nodes
        .edge_store
        .dispatch_human("alice", add_task("after-migration"))
        .await
        .expect("human");
    converged(&nodes).await;
    assert!(
        nodes
            .cloud_store
            .snapshot()
            .main_state
            .tasks
            .contains_key("after-migration")
    );
    assert_eq!(
        nodes.cloud.edge_address().port(),
        new_port,
        "the cloud follows the edge to its new address"
    );
    // 移行後もクラウド AI の要求は届く
    let token = agent_token(&nodes.authority, SideEffectLevel::Reversible);
    nodes
        .cloud
        .dispatch_agent("cloud-ai", &token, None, &add_task("AI-after"))
        .await
        .expect("agent request after migration");
    nodes.cloud.close().await;
    nodes.edge.close().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires QUIC sockets and ring")]
async fn resync_request_resends_a_snapshot_and_the_log_continues() {
    let nodes = boot().await;
    nodes
        .edge_store
        .dispatch_human("alice", add_task("T-1"))
        .await
        .expect("human");
    converged(&nodes).await;

    nodes.cloud.request_resync("test").await.expect("resync");
    for id in ["T-2", "T-3"] {
        nodes
            .edge_store
            .dispatch_human("alice", add_task(id))
            .await
            .expect("human");
    }
    converged(&nodes).await;
    timeout(Duration::from_secs(5), nodes.cloud.wait_until_synced())
        .await
        .expect("still synced")
        .expect("synced");
    nodes.cloud.close().await;
    nodes.edge.close().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires QUIC sockets and ring")]
async fn cloud_rejects_an_edge_serving_another_domain() {
    let edge_id = NodeIdentity::generate().expect("edge");
    let cloud_id = NodeIdentity::generate().expect("cloud");
    let listener = CloudListener::bind(
        &HostNetwork,
        loopback(),
        &SyncConfig::new(cloud_id.clone(), edge_id.fingerprint()),
    )
    .expect("bind");
    let addr = listener.local_addr().expect("addr");
    // エッジは VFS のプライマリ、クラウドはワークスペースのレプリカ
    let vfs_primary = OsCoreStore::<penumbra_vfs::VfsDomain>::spawn(
        Arc::new(CapabilityAuthority::new_ephemeral(
            "edge",
            penumbra_hal::env::system(),
        )),
        1,
        64,
    )
    .0;
    let edge_config = SyncConfig::new(edge_id, cloud_id.fingerprint());
    let (edge, cloud) = tokio::join!(
        EdgeSync::connect(host(), loopback(), addr, &edge_config, vfs_primary),
        listener.accept(replica()),
    );
    let err = cloud.expect_err("domain mismatch");
    assert!(
        matches!(&err, SyncError::Protocol(reason) if reason.contains("'vfs'") && reason.contains("'workspace'")),
        "{err}"
    );
    if let Ok(edge) = edge {
        edge.close().await;
    }
}

// ─── VFS の複製（ADR-0051） ────────────────────────────────────────────────────

fn vfs_write(path: &str, content: &str) -> penumbra_vfs::VfsAction {
    penumbra_vfs::VfsAction::WriteFile {
        path: path.to_string(),
        content: content.to_string(),
        base_hash: None,
    }
}

/// レプリカの VFS がエッジと同じリビジョン・ファイル・内容になるまで待つ。
async fn vfs_converged(
    edge: &StoreHandle<penumbra_vfs::VfsDomain>,
    cloud: &StoreHandle<penumbra_vfs::VfsDomain>,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (e, c) = (edge.snapshot(), cloud.snapshot());
        if e.revision == c.revision && e.main_state == c.main_state {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "VFS replica did not converge: edge {:?} ({} blobs), cloud {:?} ({} blobs)",
            e.revision,
            e.main_state.blobs.len(),
            c.revision,
            c.main_state.blobs.len(),
        );
        sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires QUIC sockets and ring")]
async fn the_vfs_replicates_with_file_contents() {
    use penumbra_vfs::{VfsAction, VfsContext, VfsDomain};

    // エッジ：ホストの一時ディレクトリを許可したストレージを持つ VFS のプライマリ
    let dir = std::env::temp_dir().join(format!("penumbra-sync-vfs-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let dir = std::fs::canonicalize(&dir).expect("canonical");
    std::fs::write(
        dir.join("disk.txt"),
        "from disk
",
    )
    .expect("seed file");
    let storage = penumbra_hal::storage::HostDirectoryStorage::new(&dir).expect("grant");
    let edge_store = OsCoreStore::<VfsDomain>::spawn_with_context(
        Arc::new(CapabilityAuthority::new_ephemeral(
            "edge",
            penumbra_hal::env::system(),
        )),
        1,
        64,
        StoreConfig::default(),
        VfsContext::with_storage(Arc::new(storage)),
    )
    .0;
    let cloud_store = OsCoreStore::<VfsDomain>::spawn_with_config(
        Arc::new(CapabilityAuthority::new_ephemeral(
            "cloud",
            penumbra_hal::env::system(),
        )),
        2,
        64,
        StoreConfig {
            role: StoreRole::Replica,
            ..StoreConfig::default()
        },
    )
    .0;

    // 接続前：ディスクから読み込み（Effect）、さらに書き込む。どちらの内容もスナップショットの blob として届く
    edge_store
        .dispatch_human(
            "alice",
            VfsAction::Mount {
                root: dir.to_string_lossy().to_string(),
            },
        )
        .await
        .expect("mount");
    let deadline = Instant::now() + Duration::from_secs(5);
    while edge_store
        .snapshot()
        .main_state
        .content("disk.txt")
        .is_none()
    {
        assert!(Instant::now() < deadline, "the edge did not load the disk");
        sleep(Duration::from_millis(20)).await;
    }
    edge_store
        .dispatch_human(
            "alice",
            vfs_write(
                "before.txt",
                "written before connecting
",
            ),
        )
        .await
        .expect("write");

    let edge_id = NodeIdentity::generate().expect("edge");
    let cloud_id = NodeIdentity::generate().expect("cloud");
    let listener = CloudListener::bind(
        &HostNetwork,
        loopback(),
        &SyncConfig::new(cloud_id.clone(), edge_id.fingerprint()),
    )
    .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let edge_config = SyncConfig::new(edge_id, cloud_id.fingerprint());
    let (edge, cloud) = tokio::join!(
        EdgeSync::connect(host(), loopback(), addr, &edge_config, edge_store.clone()),
        listener.accept(cloud_store.clone()),
    );
    let (edge, cloud) = (edge.expect("edge"), cloud.expect("cloud"));
    timeout(Duration::from_secs(5), cloud.wait_until_synced())
        .await
        .expect("snapshot within 5 s")
        .expect("synced");
    vfs_converged(&edge_store, &cloud_store).await;
    assert_eq!(
        cloud_store.snapshot().main_state.content("before.txt"),
        Some(
            "written before connecting
"
        )
    );

    assert_eq!(
        cloud_store.snapshot().main_state.content("disk.txt"),
        Some(
            "from disk
"
        )
    );

    // 接続後：書き込み（複製ログの Action）とディスクへの書き出し（複製ログの Effect の結果）
    edge_store
        .dispatch_human(
            "alice",
            vfs_write(
                "after.txt",
                "written after connecting
",
            ),
        )
        .await
        .expect("write");
    edge_store
        .dispatch_human("alice", VfsAction::CommitToDisk {})
        .await
        .expect("commit");
    let deadline = Instant::now() + Duration::from_secs(5);
    while cloud_store.snapshot().main_computed.pending_disk_changes != 0
        || cloud_store
            .snapshot()
            .main_state
            .content("after.txt")
            .is_none()
    {
        assert!(Instant::now() < deadline, "the flush did not replicate");
        sleep(Duration::from_millis(20)).await;
    }
    vfs_converged(&edge_store, &cloud_store).await;
    assert_eq!(
        std::fs::read_to_string(dir.join("after.txt")).expect("flushed"),
        "written after connecting
"
    );

    // 再同期のスナップショットでも内容が保たれる
    cloud.request_resync("test").await.expect("resync");
    edge_store
        .dispatch_human(
            "alice",
            vfs_write(
                "after-resync.txt",
                "x
",
            ),
        )
        .await
        .expect("write");
    vfs_converged(&edge_store, &cloud_store).await;
    assert_eq!(
        cloud_store.snapshot().main_state.content("disk.txt"),
        Some(
            "from disk
"
        )
    );

    cloud.close().await;
    edge.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}
