//! エッジ・クラウド間の `StateSyncService`（Milestone 4、ADR-0045）。
//!
//! QUIC（`quinn`）の 3 本の双方向ストリーム上で、エッジ主導の Main 複製（ADR-0044）、
//! クラウド AI の Action 転送、スナップショットなどのバルクデータを運ぶ。
//! メッセージは Protobuf（`proto/state_sync.proto`、prost の derive）を gRPC と同じ
//! 長さ接頭辞で区切る。ノード間は証明書ピン留めの相互 TLS 1.3 で認証する。
//! 切断は keep-alive とアイドルタイムアウトで検出し、`supervise` が自動で再接続する（ADR-0052）。

pub mod framing;
pub mod proto;
pub mod session;
pub mod supervise;
pub mod tls;

pub use session::{CloudListener, CloudSession, EdgeSync, SyncConfig, SyncError};
pub use supervise::{CloudSupervisor, EdgeSupervisor, LinkState, LinkStatus, ReconnectPolicy};
pub use tls::{Fingerprint, NodeIdentity};
