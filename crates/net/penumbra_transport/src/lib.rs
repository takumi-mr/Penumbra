//! トランスポートの Capability（ADR-0047 / ADR-0050）。
//!
//! 承認コンソール・L7 ゲートウェイ・エッジ同期は、ホストのソケットを直接開かず、
//! 起動時に渡されたネットワークの Capability を通じてだけ通信する。
//! - `StreamNetwork` / `StreamListener`: 順序付きバイトストリーム（TCP 相当）。
//! - `quic::DatagramNetwork`（`quic` 機能）: QUIC エンドポイント用の UDP ソケット。
//!
//! ホストの実装はプラットフォーム境界の内側（`penumbra_hal_net`）にあり、
//! マイクロカーネルではユーザー空間のネットワークスタック（Milestone 5）に置き換わる。
//! `memory::MemoryNetwork` は OS を使わないプロセス内の実装で、テストに使う。

use std::fmt;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use tokio::io::{AsyncRead, AsyncWrite};

pub mod memory;
#[cfg(feature = "quic")]
pub mod quic;

/// `Send` な boxed future。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 双方向のバイトストリーム。
pub trait ByteStream: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin> ByteStream for T {}

/// 型を消したバイトストリーム。
pub type BoxedStream = Box<dyn ByteStream>;

/// 接続の待ち受け。
pub trait StreamListener: Send + Sync + fmt::Debug {
    /// 実際に待ち受けているアドレス（ポート 0 を指定した場合は割り当てられたもの）。
    fn local_addr(&self) -> SocketAddr;

    /// 次の接続を受け入れ、ストリームと相手のアドレスを返す。キャンセル安全であること。
    fn accept(&self) -> BoxFuture<'_, io::Result<(BoxedStream, SocketAddr)>>;
}

/// バイトストリームのネットワーク。待ち受けと接続を、許可された範囲でだけ行う。
pub trait StreamNetwork: Send + Sync + fmt::Debug {
    /// `addr` で待ち受ける。
    fn listen(&self, addr: SocketAddr) -> BoxFuture<'_, io::Result<Box<dyn StreamListener>>>;

    /// `addr` へ接続する。
    fn connect(&self, addr: SocketAddr) -> BoxFuture<'_, io::Result<BoxedStream>>;
}
