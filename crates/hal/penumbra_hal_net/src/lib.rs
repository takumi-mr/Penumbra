//! ホストのネットワーク（プラットフォームのクレート、ADR-0047 / ADR-0050）。
//!
//! `penumbra_transport` のトレイトを、ホスト OS のソケット（tokio の TCP と UDP）で実装する。
//! ホストのソケットを直接開いてよいのは、このクレートを含むプラットフォームのクレートだけ
//! （`task core-purity` / CI で検証）。上位層はここで作った `HostNetwork` を起動時に受け取る。

use penumbra_transport::{BoxFuture, BoxedStream, StreamListener, StreamNetwork};
use std::io;
use std::net::SocketAddr;
use tokio::net::{TcpListener, TcpStream};

/// ホスト OS のネットワーク。
#[derive(Debug, Clone, Copy, Default)]
pub struct HostNetwork;

impl StreamNetwork for HostNetwork {
    fn listen(&self, addr: SocketAddr) -> BoxFuture<'_, io::Result<Box<dyn StreamListener>>> {
        Box::pin(async move {
            let listener = TcpListener::bind(addr).await?;
            let local_addr = listener.local_addr()?;
            Ok(Box::new(HostListener {
                listener,
                local_addr,
            }) as Box<dyn StreamListener>)
        })
    }

    fn connect(&self, addr: SocketAddr) -> BoxFuture<'_, io::Result<BoxedStream>> {
        Box::pin(async move {
            let stream = TcpStream::connect(addr).await?;
            Ok(Box::new(stream) as BoxedStream)
        })
    }
}

#[cfg(feature = "quic")]
impl penumbra_transport::quic::DatagramNetwork for HostNetwork {
    fn bind_quic_socket(
        &self,
        addr: SocketAddr,
    ) -> io::Result<penumbra_transport::quic::QuicSocket> {
        use quinn::Runtime as _;
        let socket = std::net::UdpSocket::bind(addr)?;
        let runtime = std::sync::Arc::new(quinn::TokioRuntime);
        Ok(penumbra_transport::quic::QuicSocket {
            socket: runtime.wrap_udp_socket(socket)?,
            runtime,
        })
    }
}

/// ホストの TCP 待ち受け。
#[derive(Debug)]
struct HostListener {
    listener: TcpListener,
    local_addr: SocketAddr,
}

impl StreamListener for HostListener {
    fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    fn accept(&self) -> BoxFuture<'_, io::Result<(BoxedStream, SocketAddr)>> {
        Box::pin(async move {
            let (stream, peer) = self.listener.accept().await?;
            Ok((Box::new(stream) as BoxedStream, peer))
        })
    }
}
