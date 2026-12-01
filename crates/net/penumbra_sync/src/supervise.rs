//! 同期セッションの自動再接続（ADR-0052）。
//!
//! - エッジ: `EdgeSync::supervise` が接続を保ち、切れたら指数バックオフで再接続する。
//!   再接続のたびに初期スナップショットから送り直すので、切断中の変更も漏れなく届く（ADR-0044）。
//! - クラウド: `CloudListener::serve` が接続を受け続ける。新しい接続は古いセッションを置き換え、
//!   ピン留めの不一致などで拒否した接続はログに残して待ち受けを続ける。
//!
//! 切断の検出は QUIC の keep-alive とアイドルタイムアウト（`SyncConfig`）に任せる。

use crate::session::{CloudListener, CloudSession, EdgeSync, SyncConfig};
use penumbra_core::replication::ReplicaBulk;
use penumbra_store::StoreHandle;
use penumbra_transport::quic::DatagramNetwork;
use serde::de::DeserializeOwned;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// 再接続の待ち時間（指数バックオフ）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconnectPolicy {
    /// 最初の再接続までの待ち時間。接続に成功するとここへ戻る。
    pub initial_delay: Duration,
    /// 待ち時間の上限。失敗が続くと倍々に伸び、ここで止まる。
    pub max_delay: Duration,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            initial_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(30),
        }
    }
}

impl ReconnectPolicy {
    /// `current` の次の待ち時間。
    #[must_use]
    pub fn next_delay(&self, current: Duration) -> Duration {
        current.saturating_mul(2).min(self.max_delay)
    }
}

/// 同期リンクの状態。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkState {
    /// 接続を試みている（エッジ）、または接続を待っている（クラウド）。
    Connecting,
    /// 相手とつながっている。
    Connected { remote: SocketAddr },
    /// 切れた。エッジは `retry_in` 後に再接続する（クラウドは次の接続を待つ）。
    Disconnected { reason: String, retry_in: Duration },
    /// 停止した。
    Stopped,
}

/// 同期リンクの状態と、これまでに確立したセッションの数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkStatus {
    pub state: LinkState,
    pub sessions: u64,
}

impl LinkStatus {
    #[must_use]
    pub fn is_connected(&self) -> bool {
        matches!(self.state, LinkState::Connected { .. })
    }
}

fn publish(status: &watch::Sender<LinkStatus>, state: LinkState) {
    status.send_modify(|s| s.state = state);
}

/// エッジの再接続を管理するタスクのハンドル。
#[derive(Debug)]
pub struct EdgeSupervisor {
    status: watch::Receiver<LinkStatus>,
    shutdown: CancellationToken,
    task: JoinHandle<()>,
}

impl EdgeSupervisor {
    /// 現在の状態。
    #[must_use]
    pub fn status(&self) -> LinkStatus {
        self.status.borrow().clone()
    }

    /// 状態の変化を購読する。
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<LinkStatus> {
        self.status.clone()
    }

    /// セッションを閉じて停止する。
    pub async fn shutdown(self) {
        self.shutdown.cancel();
        if let Err(e) = self.task.await {
            warn!(error = %e, "edge sync supervisor ended abnormally");
        }
    }
}

impl EdgeSync {
    /// `cloud` との同期を保つ。切れたら `policy` に従って再接続し、そのたびにスナップショットから
    /// 送り直す。接続の失敗（相手が未起動・ピン留めの不一致など）も再試行する。
    #[must_use]
    pub fn supervise<D: ReplicaBulk>(
        network: Arc<dyn DatagramNetwork>,
        bind: SocketAddr,
        cloud: SocketAddr,
        config: SyncConfig,
        store: StoreHandle<D>,
        policy: ReconnectPolicy,
    ) -> EdgeSupervisor {
        let (status_tx, status) = watch::channel(LinkStatus {
            state: LinkState::Connecting,
            sessions: 0,
        });
        let shutdown = CancellationToken::new();
        let stop = shutdown.clone();
        let task = tokio::spawn(async move {
            let mut delay = policy.initial_delay;
            loop {
                publish(&status_tx, LinkState::Connecting);
                let attempt = tokio::select! {
                    () = stop.cancelled() => break,
                    attempt = EdgeSync::connect(network.clone(), bind, cloud, &config, store.clone()) => attempt,
                };
                let reason = match attempt {
                    Ok(sync) => {
                        delay = policy.initial_delay;
                        status_tx.send_modify(|s| {
                            s.sessions += 1;
                            s.state = LinkState::Connected { remote: cloud };
                        });
                        let closed = tokio::select! {
                            () = stop.cancelled() => None,
                            reason = sync.closed() => Some(reason),
                        };
                        sync.close().await;
                        match closed {
                            Some(reason) => reason.to_string(),
                            None => break,
                        }
                    }
                    Err(e) => e.to_string(),
                };
                warn!(%cloud, %reason, retry_in = ?delay, "edge sync disconnected; reconnecting");
                publish(
                    &status_tx,
                    LinkState::Disconnected {
                        reason,
                        retry_in: delay,
                    },
                );
                tokio::select! {
                    () = stop.cancelled() => break,
                    () = tokio::time::sleep(delay) => {}
                }
                delay = policy.next_delay(delay);
            }
            publish(&status_tx, LinkState::Stopped);
            info!(%cloud, "edge sync supervisor stopped");
        });
        EdgeSupervisor {
            status,
            shutdown,
            task,
        }
    }
}

/// クラウドの待ち受けを管理するタスクのハンドル。
pub struct CloudSupervisor<D: ReplicaBulk> {
    status: watch::Receiver<LinkStatus>,
    session: watch::Receiver<Option<Arc<CloudSession<D>>>>,
    shutdown: CancellationToken,
    task: JoinHandle<()>,
}

impl<D: ReplicaBulk> std::fmt::Debug for CloudSupervisor<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudSupervisor")
            .field("status", &*self.status.borrow())
            .finish_non_exhaustive()
    }
}

impl<D: ReplicaBulk> CloudSupervisor<D> {
    /// 現在の状態。
    #[must_use]
    pub fn status(&self) -> LinkStatus {
        self.status.borrow().clone()
    }

    /// 状態の変化を購読する。
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<LinkStatus> {
        self.status.clone()
    }

    /// 現在のセッション（クラウド AI の要求の送り先）。つながっていなければ `None`。
    #[must_use]
    pub fn session(&self) -> Option<Arc<CloudSession<D>>> {
        self.session.borrow().clone()
    }

    /// 現在のセッションの変化を購読する。
    #[must_use]
    pub fn subscribe_session(&self) -> watch::Receiver<Option<Arc<CloudSession<D>>>> {
        self.session.clone()
    }

    /// 待ち受けとセッションを閉じて停止する。
    pub async fn shutdown(self) {
        self.shutdown.cancel();
        if let Err(e) = self.task.await {
            warn!(error = %e, "cloud sync supervisor ended abnormally");
        }
    }
}

impl CloudListener {
    /// エッジからの接続を受け続け、`replica` へ同期する。新しい接続は古いセッションを置き換える
    /// （エッジの再接続）。拒否した接続（ピン留めの不一致・ドメイン違いなど）はログに残して待ち受けを続ける。
    #[must_use]
    pub fn serve<D>(self, replica: StoreHandle<D>) -> CloudSupervisor<D>
    where
        D: ReplicaBulk,
        D::State: DeserializeOwned,
        D::EffectResult: DeserializeOwned,
    {
        let (status_tx, status) = watch::channel(LinkStatus {
            state: LinkState::Connecting,
            sessions: 0,
        });
        let (session_tx, session) = watch::channel(None);
        let shutdown = CancellationToken::new();
        let stop = shutdown.clone();
        let task = tokio::spawn(async move {
            let mut current: Option<Arc<CloudSession<D>>> = None;
            loop {
                let watched = current.clone();
                let closed = async move {
                    match watched {
                        Some(session) => session.closed().await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    () = stop.cancelled() => break,
                    reason = closed => {
                        warn!(%reason, "edge disconnected; waiting for it to reconnect");
                        current = None;
                        session_tx.send_replace(None);
                        publish(
                            &status_tx,
                            LinkState::Disconnected {
                                reason: reason.to_string(),
                                retry_in: Duration::ZERO,
                            },
                        );
                    }
                    accepted = self.accept(replica.clone()) => match accepted {
                        Ok(session) => {
                            let session = Arc::new(session);
                            let remote = session.edge_address();
                            if let Some(old) = current.replace(session.clone()) {
                                old.disconnect("replaced by a new connection from the edge");
                            }
                            session_tx.send_replace(Some(session));
                            status_tx.send_modify(|s| {
                                s.sessions += 1;
                                s.state = LinkState::Connected { remote };
                            });
                        }
                        Err(e) => warn!(error = %e, "rejected an edge connection"),
                    },
                }
            }
            if let Some(session) = current.take() {
                session.disconnect("cloud shutting down");
            }
            session_tx.send_replace(None);
            publish(&status_tx, LinkState::Stopped);
            info!("cloud sync supervisor stopped");
        });
        CloudSupervisor {
            status,
            session,
            shutdown,
            task,
        }
    }
}
