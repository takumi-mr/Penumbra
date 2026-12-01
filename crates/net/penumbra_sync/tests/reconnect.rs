//! 同期セッションの自動再接続（ADR-0052）の統合テスト。ループバックの QUIC を使う。

use penumbra_capability::CapabilityAuthority;
use penumbra_core::replication::StoreRole;
use penumbra_demo::{WorkspaceAction, WorkspaceDomain};
use penumbra_hal_net::HostNetwork;
use penumbra_store::{OsCoreStore, StoreConfig, StoreHandle};
use penumbra_sync::{
    CloudListener, EdgeSync, LinkState, LinkStatus, NodeIdentity, ReconnectPolicy, SyncConfig,
};
use penumbra_transport::quic::DatagramNetwork;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::{Instant, sleep, timeout};

fn loopback() -> SocketAddr {
    "127.0.0.1:0".parse().expect("addr")
}

fn host() -> Arc<dyn DatagramNetwork> {
    Arc::new(HostNetwork)
}

/// テスト用の短い再接続間隔。
fn fast() -> ReconnectPolicy {
    ReconnectPolicy {
        initial_delay: Duration::from_millis(50),
        max_delay: Duration::from_millis(200),
    }
}

fn store(role: StoreRole, node_id: u32) -> StoreHandle<WorkspaceDomain> {
    OsCoreStore::<WorkspaceDomain>::spawn_with_config(
        Arc::new(CapabilityAuthority::new_ephemeral(
            "node",
            penumbra_hal::env::system(),
        )),
        node_id,
        64,
        StoreConfig {
            role,
            ..StoreConfig::default()
        },
    )
    .0
}

fn add_task(id: &str) -> WorkspaceAction {
    WorkspaceAction::AddTask {
        id: id.to_string(),
        title: format!("task {id}"),
        priority: 1,
    }
}

/// 状態が `pred` を満たすまで待つ。
async fn wait_status(
    rx: &mut watch::Receiver<LinkStatus>,
    what: &str,
    pred: impl Fn(&LinkStatus) -> bool,
) {
    let waited = timeout(Duration::from_secs(10), rx.wait_for(|s| pred(s)))
        .await
        .map(|r| r.map(|_| ()));
    match waited {
        Ok(result) => result.expect("supervisor alive"),
        Err(elapsed) => panic!("{elapsed} waiting for {what}: {:?}", *rx.borrow()),
    }
}

/// レプリカがプライマリと同じリビジョン・状態になるまで待つ。
async fn converged(edge: &StoreHandle<WorkspaceDomain>, cloud: &StoreHandle<WorkspaceDomain>) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (e, c) = (edge.snapshot(), cloud.snapshot());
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

struct Pair {
    edge: SyncConfig,
    cloud: SyncConfig,
}

fn pair() -> Pair {
    let edge_id = NodeIdentity::generate().expect("edge");
    let cloud_id = NodeIdentity::generate().expect("cloud");
    Pair {
        cloud: SyncConfig::new(cloud_id.clone(), edge_id.fingerprint()),
        edge: SyncConfig::new(edge_id, cloud_id.fingerprint()),
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires QUIC sockets and ring")]
async fn the_edge_reconnects_after_the_session_drops_and_resyncs() {
    let keys = pair();
    let (edge_store, cloud_store) = (store(StoreRole::Primary, 1), store(StoreRole::Replica, 2));
    let listener = CloudListener::bind(&HostNetwork, loopback(), &keys.cloud).expect("bind");
    let addr = listener.local_addr().expect("addr");
    let cloud = listener.serve(cloud_store.clone());
    let edge = EdgeSync::supervise(
        host(),
        loopback(),
        addr,
        keys.edge,
        edge_store.clone(),
        fast(),
    );
    let (mut edge_status, mut cloud_status) = (edge.subscribe(), cloud.subscribe());

    wait_status(
        &mut edge_status,
        "the first session",
        LinkStatus::is_connected,
    )
    .await;
    edge_store
        .dispatch_human("alice", add_task("T-1"))
        .await
        .expect("human");
    converged(&edge_store, &cloud_store).await;

    // クラウドがセッションを切る。切れている間の変更も、再接続後のスナップショットで届く
    cloud
        .session()
        .expect("current session")
        .disconnect("test drops the link");
    edge_store
        .dispatch_human("alice", add_task("T-2"))
        .await
        .expect("human while reconnecting");
    wait_status(&mut edge_status, "a second session", |s| {
        s.sessions >= 2 && s.is_connected()
    })
    .await;
    wait_status(&mut cloud_status, "the cloud to accept again", |s| {
        s.sessions >= 2 && s.is_connected()
    })
    .await;
    converged(&edge_store, &cloud_store).await;

    // 再接続後も複製ログが続く
    edge_store
        .dispatch_human("alice", add_task("T-3"))
        .await
        .expect("human");
    converged(&edge_store, &cloud_store).await;

    edge.shutdown().await;
    cloud.shutdown().await;
    assert_eq!(edge_status.borrow().state, LinkState::Stopped);
    assert_eq!(cloud_status.borrow().state, LinkState::Stopped);
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires QUIC sockets and ring")]
async fn the_edge_keeps_retrying_until_the_cloud_comes_up() {
    let mut keys = pair();
    // 相手が応答しない間の接続試行は、アイドルタイムアウトで打ち切られて再試行される
    keys.edge.idle_timeout = Duration::from_millis(300);
    keys.edge.keep_alive = Duration::from_millis(100);
    let (edge_store, cloud_store) = (store(StoreRole::Primary, 1), store(StoreRole::Replica, 2));
    edge_store
        .dispatch_human("alice", add_task("T-1"))
        .await
        .expect("human");

    // まだ誰も待ち受けていないポートへ接続させる
    let port = std::net::UdpSocket::bind(loopback())
        .and_then(|s| s.local_addr())
        .expect("free port")
        .port();
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let edge = EdgeSync::supervise(
        host(),
        loopback(),
        addr,
        keys.edge,
        edge_store.clone(),
        fast(),
    );
    let mut edge_status = edge.subscribe();
    wait_status(&mut edge_status, "a failed attempt", |s| {
        matches!(s.state, LinkState::Disconnected { .. })
    })
    .await;
    assert_eq!(edge.status().sessions, 0);

    let listener = CloudListener::bind(&HostNetwork, addr, &keys.cloud).expect("bind late");
    let cloud = listener.serve(cloud_store.clone());
    wait_status(&mut edge_status, "the late cloud", LinkStatus::is_connected).await;
    converged(&edge_store, &cloud_store).await;

    edge.shutdown().await;
    cloud.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires QUIC sockets and ring")]
async fn the_cloud_keeps_serving_after_rejecting_an_unpinned_edge() {
    let keys = pair();
    let (edge_store, cloud_store) = (store(StoreRole::Primary, 1), store(StoreRole::Replica, 2));
    let listener = CloudListener::bind(&HostNetwork, loopback(), &keys.cloud).expect("bind");
    let addr = listener.local_addr().expect("addr");
    let cloud = listener.serve(cloud_store.clone());

    // ピン留めされていないエッジは拒否される
    let impostor = SyncConfig::new(
        NodeIdentity::generate().expect("impostor"),
        keys.cloud.identity.fingerprint(),
    );
    let attempt = timeout(
        Duration::from_secs(5),
        EdgeSync::connect(
            host(),
            loopback(),
            addr,
            &impostor,
            store(StoreRole::Primary, 3),
        ),
    )
    .await
    .expect("the attempt finishes");
    if let Ok(sync) = attempt {
        // ハンドシェイクの最後で拒否されるため、接続直後に閉じられる
        timeout(Duration::from_secs(5), sync.closed())
            .await
            .expect("the cloud closes the impostor");
        sync.close().await;
    }
    assert_eq!(cloud.status().sessions, 0);

    // 正しいエッジはその後もつながる
    let edge = EdgeSync::supervise(
        host(),
        loopback(),
        addr,
        keys.edge,
        edge_store.clone(),
        fast(),
    );
    let mut cloud_status = cloud.subscribe();
    wait_status(
        &mut cloud_status,
        "the pinned edge",
        LinkStatus::is_connected,
    )
    .await;
    edge_store
        .dispatch_human("alice", add_task("T-1"))
        .await
        .expect("human");
    converged(&edge_store, &cloud_store).await;
    assert_eq!(cloud.status().sessions, 1);

    edge.shutdown().await;
    cloud.shutdown().await;
}

#[test]
fn backoff_doubles_up_to_the_limit() {
    let policy = ReconnectPolicy {
        initial_delay: Duration::from_millis(100),
        max_delay: Duration::from_millis(350),
    };
    let mut delay = policy.initial_delay;
    let mut seen = vec![delay];
    for _ in 0..4 {
        delay = policy.next_delay(delay);
        seen.push(delay);
    }
    assert_eq!(
        seen,
        [100, 200, 350, 350, 350]
            .map(Duration::from_millis)
            .to_vec()
    );
}
