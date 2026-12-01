//! `MemoryNetwork`（ADR-0050）の動作テスト。OS を使わない。
//! I/O ドライバを持たない tokio ランタイムで動かすので、Miri でも実行できる。

use penumbra_transport::StreamNetwork;
use penumbra_transport::memory::MemoryNetwork;
use std::io::ErrorKind;
use std::net::SocketAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// I/O・時刻ドライバなしのランタイムで `fut` を完了まで動かす（OS の I/O 機構を使わない）。
fn run<F: std::future::Future>(fut: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("driverless runtime")
        .block_on(fut)
}

fn addr(s: &str) -> SocketAddr {
    s.parse().expect("valid socket address")
}

#[test]
fn connect_and_exchange_bytes_both_ways() {
    run(async {
        let net = MemoryNetwork::new();
        let listener = net.listen(addr("127.0.0.1:0")).await.unwrap();
        let local = listener.local_addr();
        assert_eq!(local.ip(), addr("127.0.0.1:0").ip());
        assert_ne!(local.port(), 0);

        let mut client = net.connect(local).await.unwrap();
        let (mut server, peer) = listener.accept().await.unwrap();
        assert!(peer.ip().is_loopback());
        assert_ne!(peer, local);

        client.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        server.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");

        server.write_all(b"pong").await.unwrap();
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"pong");

        // 片側を閉じると相手は EOF を読む
        drop(server);
        assert_eq!(client.read(&mut buf).await.unwrap(), 0);
    });
}

#[test]
fn connecting_to_nothing_is_refused() {
    run(async {
        let net = MemoryNetwork::new();
        let err = net.connect(addr("127.0.0.1:4000")).await.err().unwrap();
        assert_eq!(err.kind(), ErrorKind::ConnectionRefused);

        // 待ち受けを閉じたアドレスへの接続も拒否され、アドレスは再利用できる
        let listener = net.listen(addr("127.0.0.1:4000")).await.unwrap();
        drop(listener);
        let err = net.connect(addr("127.0.0.1:4000")).await.err().unwrap();
        assert_eq!(err.kind(), ErrorKind::ConnectionRefused);
        assert!(net.listen(addr("127.0.0.1:4000")).await.is_ok());
    });
}

#[test]
fn a_bound_address_cannot_be_bound_twice() {
    run(async {
        let net = MemoryNetwork::new();
        let _first = net.listen(addr("127.0.0.1:5000")).await.unwrap();
        let err = net.listen(addr("127.0.0.1:5000")).await.err().unwrap();
        assert_eq!(err.kind(), ErrorKind::AddrInUse);

        // 自動割り当ては使用中のポートを避ける
        let a = net.listen(addr("127.0.0.1:0")).await.unwrap();
        let b = net.listen(addr("127.0.0.1:0")).await.unwrap();
        assert_ne!(a.local_addr(), b.local_addr());
    });
}

#[test]
fn separate_networks_are_isolated() {
    run(async {
        let a = MemoryNetwork::new();
        let b = MemoryNetwork::new();
        let listener = a.listen(addr("127.0.0.1:6000")).await.unwrap();
        assert_eq!(
            b.connect(listener.local_addr()).await.err().unwrap().kind(),
            ErrorKind::ConnectionRefused
        );
        // クローンは同じネットワークを共有する
        assert!(a.clone().connect(listener.local_addr()).await.is_ok());
    });
}
