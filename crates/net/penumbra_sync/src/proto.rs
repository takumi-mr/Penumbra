//! `StateSyncService` のメッセージ（ADR-0045）。`proto/state_sync.proto` と同じ定義を
//! prost の derive で記述する（`protoc` を使わない）。
//!
//! ドメイン固有の型（Action・Effect 結果・状態・差分）はドメインごとに異なるため、
//! Protobuf のメッセージには serde の JSON 表現を `bytes` として載せる。

use prost::{Message, Oneof};

/// プロトコルのバージョン。互換性のない変更で上げる。
/// 2: スナップショットを `SnapshotPayload`（状態の JSON と `BulkEntry`）で送る（ADR-0051）。
pub const PROTOCOL_VERSION: u32 = 2;

/// 各ストリームの先頭 1 バイト。エッジがストリームを開いた順に関係なく役割を識別する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum StreamKind {
    /// Stream 0：Main の複製ログ（エッジ → クラウド）。
    Replication = 0,
    /// Stream 1：クラウド AI の Action 要求と、エッジからの応答・ブランチ更新。
    Agent = 1,
    /// Stream 2：スナップショットなどのバルクデータと、再同期要求。
    Bulk = 2,
}

impl StreamKind {
    #[must_use]
    pub fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::Replication),
            1 => Some(Self::Agent),
            2 => Some(Self::Bulk),
            _ => None,
        }
    }
}

/// 接続直後にエッジが Stream 0 で送る。
#[derive(Clone, PartialEq, Message)]
pub struct Hello {
    #[prost(uint32, tag = "1")]
    pub protocol_version: u32,
    /// `StateDomain::domain_name()`。クラウドのレプリカと一致しなければ切断する。
    #[prost(string, tag = "2")]
    pub domain: String,
    #[prost(uint32, tag = "3")]
    pub node_id: u32,
}

/// Stream 0（エッジ → クラウド）。
#[derive(Clone, PartialEq, Message)]
pub struct ReplicationFrame {
    #[prost(oneof = "replication_frame::Kind", tags = "1, 2")]
    pub kind: Option<replication_frame::Kind>,
}

pub mod replication_frame {
    use super::{Hello, Oneof};

    #[derive(Clone, PartialEq, Oneof)]
    pub enum Kind {
        #[prost(message, tag = "1")]
        Hello(Hello),
        /// `ReplicationDelta` の JSON。
        #[prost(bytes, tag = "2")]
        DeltaJson(Vec<u8>),
    }
}

/// クラウド AI の Action 要求（クラウド → エッジ）。エッジは `Origin::Agent` として処理する。
#[derive(Clone, PartialEq, Message)]
pub struct AgentRequest {
    #[prost(uint64, tag = "1")]
    pub request_id: u64,
    #[prost(string, tag = "2")]
    pub agent_id: String,
    /// エッジが発行した（縮小委譲済みの）`CapabilityToken` の JSON。
    #[prost(bytes, tag = "3")]
    pub token_json: Vec<u8>,
    /// 続けて操作する `ShadowBranch`（UUID）。空なら新しいブランチ。
    #[prost(string, tag = "4")]
    pub branch_id: String,
    /// ドメインの Action の JSON。
    #[prost(bytes, tag = "5")]
    pub action_json: Vec<u8>,
}

/// `AgentRequest` への応答（エッジ → クラウド）。
#[derive(Clone, PartialEq, Message)]
pub struct AgentResponse {
    #[prost(uint64, tag = "1")]
    pub request_id: u64,
    #[prost(oneof = "agent_response::Result", tags = "2, 3")]
    pub result: Option<agent_response::Result>,
}

pub mod agent_response {
    use super::Oneof;

    #[derive(Clone, PartialEq, Oneof)]
    pub enum Result {
        /// `DispatchOutcome` の JSON。
        #[prost(bytes, tag = "2")]
        OutcomeJson(Vec<u8>),
        /// `StoreError` などの説明。
        #[prost(string, tag = "3")]
        Error(String),
    }
}

/// `ShadowBranch` の変化の通知（エッジ → クラウド）。
#[derive(Clone, PartialEq, Message)]
pub struct BranchUpdate {
    #[prost(string, tag = "1")]
    pub branch_id: String,
    /// `shadow_updated` / `approval_required` / `conflicted` / `approved` / `rejected`。
    #[prost(string, tag = "2")]
    pub kind: String,
    #[prost(string, tag = "3")]
    pub agent_id: String,
    #[prost(uint64, tag = "4")]
    pub revision: u64,
    /// 承認待ちの要約や競合の理由。
    #[prost(string, tag = "5")]
    pub detail: String,
    /// `StateDiff` の JSON（差分がある通知のみ）。
    #[prost(bytes, tag = "6")]
    pub diff_json: Vec<u8>,
}

/// Stream 1（双方向）。
#[derive(Clone, PartialEq, Message)]
pub struct AgentFrame {
    #[prost(oneof = "agent_frame::Kind", tags = "1, 2, 3")]
    pub kind: Option<agent_frame::Kind>,
}

pub mod agent_frame {
    use super::{AgentRequest, AgentResponse, BranchUpdate, Oneof};

    #[derive(Clone, PartialEq, Oneof)]
    pub enum Kind {
        #[prost(message, tag = "1")]
        Request(AgentRequest),
        #[prost(message, tag = "2")]
        Response(AgentResponse),
        #[prost(message, tag = "3")]
        BranchUpdate(BranchUpdate),
    }
}

/// スナップショットの分割片（エッジ → クラウド）。
#[derive(Clone, PartialEq, Message)]
pub struct SnapshotChunk {
    #[prost(uint64, tag = "1")]
    pub transfer_id: u64,
    #[prost(uint32, tag = "2")]
    pub seq: u32,
    #[prost(bytes, tag = "3")]
    pub data: Vec<u8>,
    #[prost(bool, tag = "4")]
    pub last: bool,
    /// 最後の片にだけ入る、全体（`SnapshotPayload` のエンコード）の SHA-256。
    #[prost(bytes, tag = "5")]
    pub sha256: Vec<u8>,
}

/// 1 回の転送で送るスナップショット全体（分割片を連結したもの、ADR-0051）。
#[derive(Clone, PartialEq, Message)]
pub struct SnapshotPayload {
    /// `ReplicaSnapshot` の JSON（serde が省くフィールドを含まない）。
    #[prost(bytes, tag = "1")]
    pub snapshot_json: Vec<u8>,
    /// `ReplicaBulk::bulk_entries`（VFS では内容ハッシュごとの blob）。
    #[prost(message, repeated, tag = "2")]
    pub entries: Vec<BulkEntry>,
}

/// スナップショットに添えるデータの 1 件。
#[derive(Clone, PartialEq, Message)]
pub struct BulkEntry {
    #[prost(string, tag = "1")]
    pub key: String,
    #[prost(bytes, tag = "2")]
    pub data: Vec<u8>,
}

/// クラウドからの再同期要求（ログの欠落・食い違いを検出したとき）。
#[derive(Clone, PartialEq, Message)]
pub struct ResyncRequest {
    #[prost(string, tag = "1")]
    pub reason: String,
}

/// Stream 2（双方向）。
#[derive(Clone, PartialEq, Message)]
pub struct BulkFrame {
    #[prost(oneof = "bulk_frame::Kind", tags = "1, 2")]
    pub kind: Option<bulk_frame::Kind>,
}

pub mod bulk_frame {
    use super::{Oneof, ResyncRequest, SnapshotChunk};

    #[derive(Clone, PartialEq, Oneof)]
    pub enum Kind {
        #[prost(message, tag = "1")]
        SnapshotChunk(SnapshotChunk),
        #[prost(message, tag = "2")]
        Resync(ResyncRequest),
    }
}
