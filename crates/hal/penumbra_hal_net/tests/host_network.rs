//! `HostNetwork`（ADR-0050）のループバックでの動作テスト。ホストのソケットを使うため Miri では実行しない。

use penumbra_hal_net::HostNetwork;
use penumbra_transport::StreamNetwork;
use std::net::SocketAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn loopback() -> SocketAddr {
    "127.0.0.1:0".parse().expect("valid socket address")
}

#[tokio::test]
#[cfg_attr(miri, ignore = "uses host sockets")]
async fn tcp_streams_over_loopback() {
    let net = HostNetwork;
    let listener = net.listen(loopback()).await.unwrap();
    let addr = listener.local_addr();
    assert_ne!(addr.port(), 0);

    let mut client = net.connect(addr).await.unwrap();
    let (mut server, peer) = listener.accept().await.unwrap();
    assert!(peer.ip().is_loopback());

    client.write_all(b"hello").await.unwrap();
    let mut buf = [0u8; 5];
    server.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"hello");
}

#[tokio::test]
#[cfg_attr(miri, ignore = "uses host sockets")]
async fn connecting_to_a_closed_port_fails() {
    let net = HostNetwork;
    let listener = net.listen(loopback()).await.unwrap();
    let addr = listener.local_addr();
    drop(listener);
    assert!(net.connect(addr).await.is_err());
}

#[cfg(feature = "quic")]
#[tokio::test]
#[cfg_attr(miri, ignore = "uses host sockets")]
async fn quic_sockets_bind_to_the_requested_address() {
    use penumbra_transport::quic::DatagramNetwork;
    let net = HostNetwork;
    let a = net.bind_quic_socket(loopback()).unwrap();
    let b = net.bind_quic_socket(loopback()).unwrap();
    let a_addr = a.socket.local_addr().unwrap();
    assert!(a_addr.ip().is_loopback());
    assert_ne!(a_addr, b.socket.local_addr().unwrap());
}
