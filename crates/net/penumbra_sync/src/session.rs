//! エッジ（プライマリ）とクラウド（レプリカ）の同期セッション（ADR-0045）。
//!
//! エッジがクラウドへ接続し、QUIC の双方向ストリームを 3 本開く。ストリームは独立しているため、
//! 大きなスナップショットの転送中も複製ログや AI の要求が待たされない（ヘッドオブラインブロッキングの回避）。
//!
//! - Stream 0（エッジ → クラウド）: `Hello` と Main の複製ログ（`ReplicationDelta`）。
//! - Stream 1（双方向）: クラウド AI の Action 要求 → エッジが `Origin::Agent` として処理した結果と、
//!   `ShadowBranch` の変化の通知。クラウドはエッジが発行したトークンの範囲でしか操作できない。
//! - Stream 2（双方向）: エッジからのスナップショット（初期化・再同期）と、クラウドからの再同期要求。

use crate::framing::{self, FrameError, HEADER_LEN};
use crate::proto::{
    self, AgentFrame, AgentRequest, AgentResponse, BranchUpdate, BulkFrame, Hello,
    PROTOCOL_VERSION, ReplicationFrame, ResyncRequest, SnapshotChunk, SnapshotPayload, StreamKind,
    agent_frame, agent_response, bulk_frame, replication_frame,
};
use crate::tls::{self, Fingerprint, NodeIdentity, TlsError};
use penumbra_capability::CapabilityToken;
use penumbra_core::core_types::StateDomain;
use penumbra_core::replication::{BulkEntry, ReplicaBulk, ReplicaSnapshot, ReplicationDelta};
use penumbra_core::runtime_model::{BranchId, StoreError, StoreEvent};
use penumbra_store::StoreHandle;
use penumbra_transport::quic::DatagramNetwork;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tracing::{info, warn};

/// スナップショットの分割サイズ。
const SNAPSHOT_CHUNK_BYTES: usize = 256 * 1024;
/// 受け付けるスナップショット全体の上限。
const MAX_SNAPSHOT_BYTES: usize = 256 * 1024 * 1024;
/// スナップショット適用前に溜めておける複製ログの上限。超えたら再同期を要求する。
const MAX_QUEUED_DELTAS: usize = 4096;

/// 同期セッションの失敗。
#[derive(Debug, Error)]
pub enum SyncError {
    #[error("TLS: {0}")]
    Tls(#[from] TlsError),
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("connection: {0}")]
    Connection(String),
    #[error("frame: {0}")]
    Frame(#[from] FrameError),
    #[error("protocol violation: {0}")]
    Protocol(String),
    #[error("the sync session is closed")]
    Closed,
    #[error("rejected by the edge: {0}")]
    Remote(String),
    #[error("encoding: {0}")]
    Encode(String),
}

/// 両端に共通の設定。
#[derive(Debug, Clone)]
pub struct SyncConfig {
    /// 自ノードの TLS 身元。
    pub identity: NodeIdentity,
    /// 相手ノードの証明書のフィンガープリント（ピン留め）。
    pub peer: Fingerprint,
    /// 1 メッセージの上限。
    pub max_message_bytes: usize,
    /// 通信がないときに送る QUIC の PING の間隔（ADR-0052）。アイドルタイムアウトより短くする。
    pub keep_alive: Duration,
    /// この時間なにも届かなければ接続を切れたとみなす（相手の停止・回線断の検出）。
    pub idle_timeout: Duration,
}

impl SyncConfig {
    #[must_use]
    pub fn new(identity: NodeIdentity, peer: Fingerprint) -> Self {
        Self {
            identity,
            peer,
            max_message_bytes: framing::DEFAULT_MAX_MESSAGE_BYTES,
            keep_alive: DEFAULT_KEEP_ALIVE,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
        }
    }

    /// QUIC のトランスポート設定（keep-alive とアイドルタイムアウト）。
    fn transport(&self) -> Result<Arc<quinn::TransportConfig>, SyncError> {
        let idle = quinn::IdleTimeout::try_from(self.idle_timeout)
            .map_err(|e| SyncError::Connection(format!("invalid idle timeout: {e}")))?;
        let mut transport = quinn::TransportConfig::default();
        transport
            .keep_alive_interval(Some(self.keep_alive))
            .max_idle_timeout(Some(idle));
        Ok(Arc::new(transport))
    }
}

/// 既定の keep-alive の間隔。
pub const DEFAULT_KEEP_ALIVE: Duration = Duration::from_secs(5);
/// 既定のアイドルタイムアウト。keep-alive を 3 回取りこぼすと切れたとみなす。
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(20);

// ─── フレームの送受信 ─────────────────────────────────────────────────────────

fn conn_err(e: impl std::fmt::Display) -> SyncError {
    SyncError::Connection(e.to_string())
}

async fn write_frame<M: prost::Message>(
    send: &mut quinn::SendStream,
    message: &M,
) -> Result<(), SyncError> {
    send.write_all(&framing::encode(message))
        .await
        .map_err(conn_err)
}

/// 1 フレーム読む。相手がストリームを正常に閉じた場合は `None`。
async fn read_frame<M: prost::Message + Default>(
    recv: &mut quinn::RecvStream,
    max: usize,
) -> Result<Option<M>, SyncError> {
    let mut header = [0u8; HEADER_LEN];
    match recv.read_exact(&mut header).await {
        Ok(()) => {}
        Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(e) => return Err(conn_err(e)),
    }
    let len = framing::payload_len(header, max)?;
    let mut payload = vec![0u8; len];
    recv.read_exact(&mut payload).await.map_err(conn_err)?;
    Ok(Some(framing::decode(&payload)?))
}

fn json<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, SyncError> {
    serde_json::to_vec(value).map_err(|e| SyncError::Encode(e.to_string()))
}

/// ネットワークの Capability から得た UDP ソケットで QUIC エンドポイントを作る（ADR-0050）。
/// `quinn::Endpoint::client` / `server` はホストのソケットを自分で開くため使わない。
fn abstract_endpoint(
    network: &dyn DatagramNetwork,
    addr: SocketAddr,
    server_config: Option<quinn::ServerConfig>,
) -> std::io::Result<quinn::Endpoint> {
    let socket = network.bind_quic_socket(addr)?;
    quinn::Endpoint::new_with_abstract_socket(
        quinn::EndpointConfig::default(),
        server_config,
        socket.socket,
        socket.runtime,
    )
}

// ─── エッジ（プライマリ） ─────────────────────────────────────────────────────

/// エッジ側の同期セッション。Main を持つプライマリのストアをクラウドへ公開する。
pub struct EdgeSync {
    network: Arc<dyn DatagramNetwork>,
    endpoint: quinn::Endpoint,
    connection: quinn::Connection,
    tasks: JoinSet<()>,
}

impl std::fmt::Debug for EdgeSync {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EdgeSync")
            .field("remote", &self.connection.remote_address())
            .finish_non_exhaustive()
    }
}

impl EdgeSync {
    /// `network` で `bind` にソケットを開いて `cloud` へ接続し、プライマリ `store` の同期を始める。
    ///
    /// # Errors
    /// ソケット・TLS 設定・接続・ストリームの確立に失敗した場合（ピン留めの不一致を含む）。
    pub async fn connect<D: ReplicaBulk>(
        network: Arc<dyn DatagramNetwork>,
        bind: SocketAddr,
        cloud: SocketAddr,
        config: &SyncConfig,
        store: StoreHandle<D>,
    ) -> Result<Self, SyncError> {
        let mut endpoint = abstract_endpoint(network.as_ref(), bind, None)?;
        let mut client = tls::client_config(&config.identity, config.peer)?;
        client.transport_config(config.transport()?);
        endpoint.set_default_client_config(client);
        let connection = endpoint
            .connect(cloud, tls::SERVER_NAME)
            .map_err(conn_err)?
            .await
            .map_err(conn_err)?;

        let open = async |kind: StreamKind| {
            let (mut send, recv) = connection.open_bi().await.map_err(conn_err)?;
            send.write_all(&[kind as u8]).await.map_err(conn_err)?;
            Ok::<_, SyncError>((send, recv))
        };
        let (mut replication_send, _replication_recv) = open(StreamKind::Replication).await?;
        let (agent_send, agent_recv) = open(StreamKind::Agent).await?;
        let (bulk_send, bulk_recv) = open(StreamKind::Bulk).await?;

        write_frame(
            &mut replication_send,
            &ReplicationFrame {
                kind: Some(replication_frame::Kind::Hello(Hello {
                    protocol_version: PROTOCOL_VERSION,
                    domain: D::domain_name().to_string(),
                    node_id: store.snapshot().hlc.node_id,
                })),
            },
        )
        .await?;
        info!(cloud = %cloud, "edge sync connected");

        let max = config.max_message_bytes;
        let mut tasks = JoinSet::new();
        let (resync_tx, resync_rx) = mpsc::channel(4);
        tasks.spawn(edge_replication(
            store.clone(),
            replication_send,
            bulk_send,
            resync_rx,
        ));
        tasks.spawn(edge_bulk_receiver(bulk_recv, resync_tx, max));
        tasks.spawn(edge_agent_service(store, agent_send, agent_recv, max));
        Ok(Self {
            network,
            endpoint,
            connection,
            tasks,
        })
    }

    /// 接続時のネットワークで `addr` に新しい UDP ソケットを開き、差し替える（回線の切り替え）。
    /// QUIC の接続移行によりセッションはそのまま続く。
    ///
    /// # Errors
    /// ソケットを開けない、または使えない場合。
    pub fn rebind(&self, addr: SocketAddr) -> std::io::Result<()> {
        let socket = self.network.bind_quic_socket(addr)?;
        self.endpoint.rebind_abstract(socket.socket)
    }

    /// 現在のローカルアドレス。
    ///
    /// # Errors
    /// ソケットのアドレスを取得できない場合。
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.endpoint.local_addr()
    }

    /// 接続が閉じられるまで待ち、その理由を返す（相手による切断・タイムアウト・認証失敗など）。
    pub async fn closed(&self) -> SyncError {
        conn_err(self.connection.closed().await)
    }

    /// セッションを閉じる。
    pub async fn close(mut self) {
        self.connection.close(0u32.into(), b"edge closing");
        self.tasks.abort_all();
        self.endpoint.wait_idle().await;
    }
}

/// スナップショットを分割して Stream 2 へ送る。
/// 状態の JSON に `ReplicaBulk` のデータを添えた `SnapshotPayload` を作る（ADR-0051）。
fn encode_snapshot<D: ReplicaBulk>(snapshot: &ReplicaSnapshot<D>) -> Result<Vec<u8>, SyncError> {
    let payload = SnapshotPayload {
        snapshot_json: json(snapshot)?,
        entries: D::bulk_entries(&snapshot.state)
            .into_iter()
            .map(|e| proto::BulkEntry {
                key: e.key,
                data: e.data,
            })
            .collect(),
    };
    Ok(prost::Message::encode_to_vec(&payload))
}

/// `SnapshotPayload` を `ReplicaSnapshot` に戻し、添えられたデータを `ReplicaBulk::restore_bulk` で検証して戻す。
fn decode_snapshot<D>(bytes: &[u8]) -> Result<ReplicaSnapshot<D>, SyncError>
where
    D: ReplicaBulk,
    D::State: DeserializeOwned,
{
    let payload: SnapshotPayload = prost::Message::decode(bytes)
        .map_err(|e| SyncError::Protocol(format!("malformed snapshot payload: {e}")))?;
    let mut snapshot: ReplicaSnapshot<D> = serde_json::from_slice(&payload.snapshot_json)
        .map_err(|e| SyncError::Protocol(format!("malformed snapshot: {e}")))?;
    let entries = payload
        .entries
        .into_iter()
        .map(|e| BulkEntry {
            key: e.key,
            data: e.data,
        })
        .collect();
    snapshot.state = D::restore_bulk(snapshot.state, entries)
        .map_err(|e| SyncError::Protocol(format!("snapshot bulk data rejected: {e}")))?;
    Ok(snapshot)
}

async fn send_snapshot<D: ReplicaBulk>(
    store: &StoreHandle<D>,
    bulk: &mut quinn::SendStream,
    transfer_id: u64,
) -> Result<(), SyncError> {
    let snapshot = store.replication_snapshot();
    let bytes = encode_snapshot(&snapshot)?;
    let digest = Sha256::digest(&bytes).to_vec();
    let chunks: Vec<&[u8]> = bytes.chunks(SNAPSHOT_CHUNK_BYTES).collect();
    let last_index = chunks.len().saturating_sub(1);
    for (seq, data) in chunks.iter().enumerate() {
        let last = seq == last_index;
        let frame = BulkFrame {
            kind: Some(bulk_frame::Kind::SnapshotChunk(SnapshotChunk {
                transfer_id,
                seq: u32::try_from(seq).map_err(|_| SyncError::Encode("too many chunks".into()))?,
                data: data.to_vec(),
                last,
                sha256: if last { digest.clone() } else { Vec::new() },
            })),
        };
        write_frame(bulk, &frame).await?;
    }
    info!(
        revision = snapshot.revision.0,
        bytes = bytes.len(),
        transfer_id,
        "snapshot sent"
    );
    Ok(())
}

/// Stream 0 へ複製ログを、必要に応じて Stream 2 へスナップショットを送る。
async fn edge_replication<D: ReplicaBulk>(
    store: StoreHandle<D>,
    mut replication: quinn::SendStream,
    mut bulk: quinn::SendStream,
    mut resync_rx: mpsc::Receiver<String>,
) {
    // 取りこぼしを防ぐため、スナップショットより先に購読する（ADR-0044）
    let mut log = store.subscribe_replication();
    let mut transfer_id = 1;
    if let Err(e) = send_snapshot(&store, &mut bulk, transfer_id).await {
        warn!(error = %e, "initial snapshot failed");
        return;
    }
    let mut resync_open = true;
    loop {
        tokio::select! {
            delta = log.recv() => match delta {
                Ok(delta) => {
                    let frame = match json(&*delta) {
                        Ok(bytes) => ReplicationFrame {
                            kind: Some(replication_frame::Kind::DeltaJson(bytes)),
                        },
                        Err(e) => {
                            warn!(error = %e, "cannot encode replication delta");
                            return;
                        }
                    };
                    if write_frame(&mut replication, &frame).await.is_err() {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    warn!(missed, "replication subscriber lagged; resending a snapshot");
                    transfer_id += 1;
                    if send_snapshot(&store, &mut bulk, transfer_id).await.is_err() {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => return,
            },
            reason = resync_rx.recv(), if resync_open => match reason {
                Some(reason) => {
                    info!(%reason, "cloud requested a resync");
                    transfer_id += 1;
                    if send_snapshot(&store, &mut bulk, transfer_id).await.is_err() {
                        return;
                    }
                }
                None => resync_open = false,
            },
        }
    }
}

/// Stream 2 でクラウドからの再同期要求を受ける。
async fn edge_bulk_receiver(
    mut bulk: quinn::RecvStream,
    resync_tx: mpsc::Sender<String>,
    max: usize,
) {
    while let Ok(Some(frame)) = read_frame::<BulkFrame>(&mut bulk, max).await {
        match frame.kind {
            Some(bulk_frame::Kind::Resync(ResyncRequest { reason })) => {
                if resync_tx.send(reason).await.is_err() {
                    return;
                }
            }
            other => warn!(?other, "unexpected bulk frame from the cloud"),
        }
    }
}

/// `StoreEvent` のうち、クラウド AI に伝えるブランチの変化を `BranchUpdate` にする。
fn branch_update(event: &StoreEvent) -> Option<BranchUpdate> {
    let diff_json = |diff| serde_json::to_vec(diff).unwrap_or_default();
    let update = match event {
        StoreEvent::ShadowUpdated {
            branch_id,
            agent_id,
            base_revision,
            diff,
        } => BranchUpdate {
            branch_id: branch_id.0.to_string(),
            kind: "shadow_updated".into(),
            agent_id: agent_id.clone(),
            revision: base_revision.0,
            detail: String::new(),
            diff_json: diff_json(diff),
        },
        StoreEvent::ApprovalRequired {
            branch_id,
            agent_id,
            summary,
            diff,
            ..
        } => BranchUpdate {
            branch_id: branch_id.0.to_string(),
            kind: "approval_required".into(),
            agent_id: agent_id.clone(),
            revision: 0,
            detail: summary.clone(),
            diff_json: diff_json(diff),
        },
        StoreEvent::BranchConflicted {
            branch_id,
            agent_id,
            reason,
        } => BranchUpdate {
            branch_id: branch_id.0.to_string(),
            kind: "conflicted".into(),
            agent_id: agent_id.clone(),
            revision: 0,
            detail: reason.clone(),
            diff_json: Vec::new(),
        },
        StoreEvent::BranchApproved {
            branch_id,
            new_revision,
            ..
        } => BranchUpdate {
            branch_id: branch_id.0.to_string(),
            kind: "approved".into(),
            agent_id: String::new(),
            revision: new_revision.0,
            detail: String::new(),
            diff_json: Vec::new(),
        },
        StoreEvent::BranchRejected { branch_id } => BranchUpdate {
            branch_id: branch_id.0.to_string(),
            kind: "rejected".into(),
            agent_id: String::new(),
            revision: 0,
            detail: String::new(),
            diff_json: Vec::new(),
        },
        _ => return None,
    };
    Some(update)
}

/// クラウド AI の要求を `Origin::Agent` としてプライマリへ渡す。
async fn handle_agent_request<D: StateDomain>(
    store: &StoreHandle<D>,
    request: AgentRequest,
) -> AgentFrame {
    let result = async {
        let token: CapabilityToken = serde_json::from_slice(&request.token_json)
            .map_err(|e| format!("malformed capability token: {e}"))?;
        let action: D::Action = serde_json::from_slice(&request.action_json)
            .map_err(|e| format!("malformed action: {e}"))?;
        let branch = if request.branch_id.is_empty() {
            None
        } else {
            Some(BranchId(
                request
                    .branch_id
                    .parse()
                    .map_err(|e| format!("malformed branch id: {e}"))?,
            ))
        };
        let outcome = store
            .dispatch_agent(request.agent_id.clone(), token, branch, action)
            .await
            .map_err(|e: StoreError| e.to_string())?;
        serde_json::to_vec(&outcome).map_err(|e| format!("cannot encode outcome: {e}"))
    }
    .await;
    if let Err(reason) = &result {
        warn!(agent = %request.agent_id, %reason, "cloud agent request rejected");
    }
    AgentFrame {
        kind: Some(agent_frame::Kind::Response(AgentResponse {
            request_id: request.request_id,
            result: Some(match result {
                Ok(outcome) => agent_response::Result::OutcomeJson(outcome),
                Err(reason) => agent_response::Result::Error(reason),
            }),
        })),
    }
}

/// Stream 1：クラウド AI の要求に応答し、ブランチの変化を通知する。
async fn edge_agent_service<D: StateDomain>(
    store: StoreHandle<D>,
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    max: usize,
) {
    let (out_tx, mut out_rx) = mpsc::channel::<AgentFrame>(256);
    let writer = tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            if write_frame(&mut send, &frame).await.is_err() {
                return;
            }
        }
    });
    let mut events = store.subscribe_events();
    let event_tx = out_tx.clone();
    let forwarder = tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(event) => {
                    if let Some(update) = branch_update(&event) {
                        let frame = AgentFrame {
                            kind: Some(agent_frame::Kind::BranchUpdate(update)),
                        };
                        if event_tx.send(frame).await.is_err() {
                            return;
                        }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    warn!(missed, "branch update forwarding lagged");
                }
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    });

    while let Ok(Some(frame)) = read_frame::<AgentFrame>(&mut recv, max).await {
        match frame.kind {
            Some(agent_frame::Kind::Request(request)) => {
                let response = handle_agent_request(&store, request).await;
                if out_tx.send(response).await.is_err() {
                    break;
                }
            }
            other => warn!(?other, "unexpected agent frame from the cloud"),
        }
    }
    forwarder.abort();
    drop(out_tx);
    let _ = writer.await;
}

// ─── クラウド（レプリカ） ─────────────────────────────────────────────────────

/// クラウド側の待ち受け。エッジからの接続を受け、レプリカのストアへ同期する。
#[derive(Debug)]
pub struct CloudListener {
    endpoint: quinn::Endpoint,
    max_message_bytes: usize,
}

type PendingRequests = Arc<Mutex<HashMap<u64, oneshot::Sender<agent_response::Result>>>>;

/// クラウド側の同期セッション。
pub struct CloudSession<D: StateDomain> {
    connection: quinn::Connection,
    agent_tx: mpsc::Sender<AgentFrame>,
    resync_tx: mpsc::Sender<String>,
    pending: PendingRequests,
    next_request: AtomicU64,
    branch_updates: broadcast::Sender<BranchUpdate>,
    synced: watch::Receiver<bool>,
    tasks: JoinSet<()>,
    _domain: std::marker::PhantomData<fn() -> D>,
}

impl<D: StateDomain> std::fmt::Debug for CloudSession<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudSession")
            .field("domain", &D::domain_name())
            .field("remote", &self.connection.remote_address())
            .finish_non_exhaustive()
    }
}

enum Inbound<D: StateDomain> {
    Delta(Box<ReplicationDelta<D>>),
    Snapshot(Box<ReplicaSnapshot<D>>),
}

impl CloudListener {
    /// `network` で `addr` にソケットを開いて待ち受ける。
    ///
    /// # Errors
    /// TLS 設定やソケットの作成に失敗した場合。
    pub fn bind(
        network: &dyn DatagramNetwork,
        addr: SocketAddr,
        config: &SyncConfig,
    ) -> Result<Self, SyncError> {
        let mut server = tls::server_config(&config.identity, config.peer)?;
        server.transport_config(config.transport()?);
        let endpoint = abstract_endpoint(network, addr, Some(server))?;
        Ok(Self {
            endpoint,
            max_message_bytes: config.max_message_bytes,
        })
    }

    /// 待ち受けアドレス。
    ///
    /// # Errors
    /// ソケットのアドレスを取得できない場合。
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.endpoint.local_addr()
    }

    /// エッジからの接続を 1 つ受け入れ、`replica`（`StoreRole::Replica` のストア）へ同期する。
    ///
    /// # Errors
    /// ピン留めの不一致、ストリームや `Hello` の不正（プロトコルの版・ドメイン名の不一致）など。
    pub async fn accept<D>(&self, replica: StoreHandle<D>) -> Result<CloudSession<D>, SyncError>
    where
        D: ReplicaBulk,
        D::State: DeserializeOwned,
        D::EffectResult: DeserializeOwned,
    {
        let max = self.max_message_bytes;
        let incoming = self.endpoint.accept().await.ok_or(SyncError::Closed)?;
        let connection = incoming.await.map_err(conn_err)?;

        let mut streams: [Option<(quinn::SendStream, quinn::RecvStream)>; 3] = [None, None, None];
        for _ in 0..3 {
            let (send, mut recv) = connection.accept_bi().await.map_err(conn_err)?;
            let mut tag = [0u8; 1];
            recv.read_exact(&mut tag).await.map_err(conn_err)?;
            let kind = StreamKind::from_tag(tag[0])
                .ok_or_else(|| SyncError::Protocol(format!("unknown stream tag {}", tag[0])))?;
            let slot = &mut streams[kind as usize];
            if slot.is_some() {
                return Err(SyncError::Protocol(format!("duplicate stream {kind:?}")));
            }
            *slot = Some((send, recv));
        }
        let [replication, agent, bulk] = streams;
        let missing = || SyncError::Protocol("missing stream".into());
        let (_replication_send, mut replication_recv) = replication.ok_or_else(missing)?;
        let (agent_send, agent_recv) = agent.ok_or_else(missing)?;
        let (bulk_send, bulk_recv) = bulk.ok_or_else(missing)?;

        let Some(ReplicationFrame {
            kind: Some(replication_frame::Kind::Hello(hello)),
        }) = read_frame::<ReplicationFrame>(&mut replication_recv, max).await?
        else {
            return Err(SyncError::Protocol("expected Hello on stream 0".into()));
        };
        if hello.protocol_version != PROTOCOL_VERSION {
            return Err(SyncError::Protocol(format!(
                "protocol version {} is not supported (expected {PROTOCOL_VERSION})",
                hello.protocol_version
            )));
        }
        if hello.domain != D::domain_name() {
            return Err(SyncError::Protocol(format!(
                "edge serves domain '{}' but this replica is '{}'",
                hello.domain,
                D::domain_name()
            )));
        }
        info!(
            edge = %connection.remote_address(),
            node_id = hello.node_id,
            "cloud sync accepted"
        );

        let mut tasks = JoinSet::new();
        let (inbound_tx, inbound_rx) = mpsc::channel::<Inbound<D>>(1024);
        let (resync_tx, resync_rx) = mpsc::channel::<String>(4);
        let (synced_tx, synced) = watch::channel(false);
        tasks.spawn(cloud_delta_reader(
            replication_recv,
            inbound_tx.clone(),
            max,
        ));
        tasks.spawn(cloud_snapshot_reader(bulk_recv, inbound_tx, max));
        tasks.spawn(cloud_resync_writer(bulk_send, resync_rx));
        tasks.spawn(cloud_applier(
            replica,
            inbound_rx,
            resync_tx.clone(),
            synced_tx,
        ));

        let (agent_tx, agent_rx) = mpsc::channel::<AgentFrame>(256);
        let pending: PendingRequests = Arc::new(Mutex::new(HashMap::new()));
        let (branch_updates, _) = broadcast::channel(256);
        tasks.spawn(cloud_agent_writer(agent_send, agent_rx));
        tasks.spawn(cloud_agent_reader(
            agent_recv,
            pending.clone(),
            branch_updates.clone(),
            max,
        ));

        Ok(CloudSession {
            connection,
            agent_tx,
            resync_tx,
            pending,
            next_request: AtomicU64::new(1),
            branch_updates,
            synced,
            tasks,
            _domain: std::marker::PhantomData,
        })
    }
}

async fn cloud_delta_reader<D>(
    mut recv: quinn::RecvStream,
    inbound: mpsc::Sender<Inbound<D>>,
    max: usize,
) where
    D: StateDomain,
    D::EffectResult: DeserializeOwned,
{
    loop {
        let frame = match read_frame::<ReplicationFrame>(&mut recv, max).await {
            Ok(Some(frame)) => frame,
            Ok(None) => return,
            Err(e) => {
                warn!(error = %e, "replication stream failed");
                return;
            }
        };
        let Some(replication_frame::Kind::DeltaJson(bytes)) = frame.kind else {
            warn!("unexpected frame on the replication stream");
            continue;
        };
        match serde_json::from_slice::<ReplicationDelta<D>>(&bytes) {
            Ok(delta) => {
                if inbound.send(Inbound::Delta(Box::new(delta))).await.is_err() {
                    return;
                }
            }
            Err(e) => warn!(error = %e, "malformed replication delta"),
        }
    }
}

async fn cloud_snapshot_reader<D>(
    mut recv: quinn::RecvStream,
    inbound: mpsc::Sender<Inbound<D>>,
    max: usize,
) where
    D: ReplicaBulk,
    D::State: DeserializeOwned,
{
    let mut transfer: Option<(u64, Vec<u8>)> = None;
    loop {
        let frame = match read_frame::<BulkFrame>(&mut recv, max).await {
            Ok(Some(frame)) => frame,
            Ok(None) => return,
            Err(e) => {
                warn!(error = %e, "bulk stream failed");
                return;
            }
        };
        let Some(bulk_frame::Kind::SnapshotChunk(chunk)) = frame.kind else {
            warn!("unexpected frame on the bulk stream");
            continue;
        };
        // 新しい転送が始まったら、途中の転送は捨てる
        let buffer = match &mut transfer {
            Some((id, buffer)) if *id == chunk.transfer_id => buffer,
            _ => {
                transfer = Some((chunk.transfer_id, Vec::new()));
                &mut transfer.as_mut().expect("just inserted").1
            }
        };
        if buffer.len() + chunk.data.len() > MAX_SNAPSHOT_BYTES {
            warn!("snapshot exceeds the size limit; dropping it");
            transfer = None;
            continue;
        }
        buffer.extend_from_slice(&chunk.data);
        if !chunk.last {
            continue;
        }
        let (_, bytes) = transfer.take().expect("transfer in progress");
        if Sha256::digest(&bytes).as_slice() != chunk.sha256.as_slice() {
            warn!("snapshot checksum mismatch; dropping it");
            continue;
        }
        match decode_snapshot::<D>(&bytes) {
            Ok(snapshot) => {
                if inbound
                    .send(Inbound::Snapshot(Box::new(snapshot)))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            Err(e) => warn!(error = %e, "snapshot rejected"),
        }
    }
}

async fn cloud_resync_writer(mut send: quinn::SendStream, mut requests: mpsc::Receiver<String>) {
    while let Some(reason) = requests.recv().await {
        let frame = BulkFrame {
            kind: Some(bulk_frame::Kind::Resync(ResyncRequest { reason })),
        };
        if write_frame(&mut send, &frame).await.is_err() {
            return;
        }
    }
}

async fn apply_delta<D: StateDomain>(
    replica: &StoreHandle<D>,
    delta: ReplicationDelta<D>,
) -> Result<(), StoreError> {
    replica.apply_replication(delta).await.map(|_| ())
}

/// 受信したスナップショットと複製ログを順にレプリカへ適用する。
/// スナップショットを適用するまでの複製ログは溜めておき、欠落や食い違いを検出したら再同期を要求する。
async fn cloud_applier<D: StateDomain>(
    replica: StoreHandle<D>,
    mut inbound: mpsc::Receiver<Inbound<D>>,
    resync: mpsc::Sender<String>,
    synced: watch::Sender<bool>,
) {
    let mut queue: Vec<ReplicationDelta<D>> = Vec::new();
    let mut ready = false;

    while let Some(message) = inbound.recv().await {
        match message {
            Inbound::Snapshot(snapshot) => {
                let revision = snapshot.revision;
                if let Err(e) = replica.reset_replica(*snapshot).await {
                    warn!(error = %e, "cannot reset the replica from the snapshot");
                    let _ = resync.send(format!("snapshot rejected: {e}")).await;
                    continue;
                }
                ready = true;
                for delta in std::mem::take(&mut queue) {
                    if let Err(e) = apply_delta(&replica, delta).await {
                        warn!(error = %e, "queued delta rejected");
                        ready = false;
                        let _ = resync.send(e.to_string()).await;
                        break;
                    }
                }
                let _ = synced.send(ready);
                info!(
                    revision = revision.0,
                    ready, "replica synchronised from snapshot"
                );
            }
            Inbound::Delta(delta) => {
                if !ready {
                    if queue.len() >= MAX_QUEUED_DELTAS {
                        queue.clear();
                        let _ = resync
                            .send("too many deltas before the snapshot".into())
                            .await;
                    } else {
                        queue.push(*delta);
                    }
                    continue;
                }
                if let Err(e) = apply_delta(&replica, *delta).await {
                    warn!(error = %e, "replication delta rejected; requesting a resync");
                    ready = false;
                    let _ = synced.send(false);
                    let _ = resync.send(e.to_string()).await;
                }
            }
        }
    }
}

async fn cloud_agent_writer(mut send: quinn::SendStream, mut frames: mpsc::Receiver<AgentFrame>) {
    while let Some(frame) = frames.recv().await {
        if write_frame(&mut send, &frame).await.is_err() {
            return;
        }
    }
}

async fn cloud_agent_reader(
    mut recv: quinn::RecvStream,
    pending: PendingRequests,
    branch_updates: broadcast::Sender<BranchUpdate>,
    max: usize,
) {
    while let Ok(Some(frame)) = read_frame::<AgentFrame>(&mut recv, max).await {
        match frame.kind {
            Some(agent_frame::Kind::Response(AgentResponse {
                request_id,
                result: Some(result),
            })) => {
                let waiter = pending
                    .lock()
                    .expect("pending map is never poisoned")
                    .remove(&request_id);
                if let Some(waiter) = waiter {
                    let _ = waiter.send(result);
                }
            }
            Some(agent_frame::Kind::BranchUpdate(update)) => {
                let _ = branch_updates.send(update);
            }
            other => warn!(?other, "unexpected agent frame from the edge"),
        }
    }
    // 接続が切れたら待っている要求を全て失敗させる
    pending
        .lock()
        .expect("pending map is never poisoned")
        .clear();
}

impl<D: StateDomain> CloudSession<D> {
    /// クラウドの AI として、エッジのプライマリへ Action を送る。エッジは `Origin::Agent` として
    /// `token` を検証してから処理する。戻り値はエッジの `DispatchOutcome` の JSON。
    ///
    /// # Errors
    /// エッジが拒否した場合（`Remote`。トークンの検証失敗・ガード違反など）、または切断された場合。
    pub async fn dispatch_agent(
        &self,
        agent_id: &str,
        token: &CapabilityToken,
        branch: Option<BranchId>,
        action: &D::Action,
    ) -> Result<serde_json::Value, SyncError> {
        let request_id = self.next_request.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .expect("pending map is never poisoned")
            .insert(request_id, tx);
        let frame = AgentFrame {
            kind: Some(agent_frame::Kind::Request(AgentRequest {
                request_id,
                agent_id: agent_id.to_string(),
                token_json: json(token)?,
                branch_id: branch.map(|b| b.0.to_string()).unwrap_or_default(),
                action_json: json(action)?,
            })),
        };
        self.agent_tx
            .send(frame)
            .await
            .map_err(|_| SyncError::Closed)?;
        match rx.await.map_err(|_| SyncError::Closed)? {
            agent_response::Result::OutcomeJson(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| SyncError::Protocol(format!("malformed outcome: {e}"))),
            agent_response::Result::Error(reason) => Err(SyncError::Remote(reason)),
        }
    }

    /// エッジの `ShadowBranch` の変化を購読する。
    #[must_use]
    pub fn subscribe_branch_updates(&self) -> broadcast::Receiver<BranchUpdate> {
        self.branch_updates.subscribe()
    }

    /// エッジにスナップショットの再送を求める。
    ///
    /// # Errors
    /// セッションが閉じている場合。
    pub async fn request_resync(&self, reason: &str) -> Result<(), SyncError> {
        self.resync_tx
            .send(reason.to_string())
            .await
            .map_err(|_| SyncError::Closed)
    }

    /// レプリカがスナップショットで初期化され、複製ログを適用できる状態になるまで待つ。
    ///
    /// # Errors
    /// その前にセッションが閉じた場合。
    pub async fn wait_until_synced(&self) -> Result<(), SyncError> {
        let mut synced = self.synced.clone();
        synced
            .wait_for(|ready| *ready)
            .await
            .map(|_| ())
            .map_err(|_| SyncError::Closed)
    }

    /// 接続が閉じられるまで待ち、その理由を返す。
    pub async fn closed(&self) -> SyncError {
        conn_err(self.connection.closed().await)
    }

    /// 接続を閉じる（共有されたセッションを外から切るとき）。各タスクはストリームの終了で止まる。
    pub fn disconnect(&self, reason: &str) {
        self.connection.close(0u32.into(), reason.as_bytes());
    }

    /// エッジの現在のアドレス（接続移行で変わる）。
    #[must_use]
    pub fn edge_address(&self) -> SocketAddr {
        self.connection.remote_address()
    }

    /// セッションを閉じる。
    pub async fn close(mut self) {
        self.connection.close(0u32.into(), b"cloud closing");
        self.tasks.abort_all();
        while self.tasks.join_next().await.is_some() {}
    }
}
