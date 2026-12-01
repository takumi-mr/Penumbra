//! QUIC エンドポイント用の UDP ソケットの Capability（`quic` 機能、ADR-0050）。
//!
//! quinn の `Endpoint::client` / `Endpoint::server` はホストの UDP ソケットを自分で開くため使わず、
//! `Endpoint::new_with_abstract_socket` にこのトレイトから得たソケットを渡す。

use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

/// QUIC エンドポイントに渡す UDP ソケットと、それを駆動する非同期ランタイム。
#[derive(Clone)]
pub struct QuicSocket {
    pub socket: Arc<dyn quinn::AsyncUdpSocket>,
    pub runtime: Arc<dyn quinn::Runtime>,
}

impl fmt::Debug for QuicSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuicSocket")
            .field("local_addr", &self.socket.local_addr().ok())
            .finish_non_exhaustive()
    }
}

/// QUIC 用の UDP ソケットを開くネットワーク。
pub trait DatagramNetwork: Send + Sync + fmt::Debug {
    /// `addr` に UDP ソケットを開く。
    ///
    /// # Errors
    /// ソケットを開けない、または許可されていないアドレスの場合。
    fn bind_quic_socket(&self, addr: SocketAddr) -> io::Result<QuicSocket>;
}
