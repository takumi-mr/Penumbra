//! 承認コンソールサーバーがネットワークの Capability を通じてだけ通信することのテスト（ADR-0050）。
//! OS のソケットを使わず、プロセス内の `MemoryNetwork` で接続・認証を検証する。

use penumbra_capability::CapabilityAuthority;
use penumbra_capability::env::Environment;
use penumbra_console::{ApprovalConsole, ApprovalConsoleServer};
use penumbra_demo::WorkspaceDomain;
use penumbra_store::OsCoreStore;
use penumbra_transport::StreamNetwork;
use penumbra_transport::memory::MemoryNetwork;
use std::io::ErrorKind;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;

fn console() -> ApprovalConsole<WorkspaceDomain> {
    let (env, _clock) = Environment::deterministic(7, 1_700_000_000_000);
    let authority = Arc::new(CapabilityAuthority::new_ephemeral("kernel", env));
    let (store, _join) = OsCoreStore::<WorkspaceDomain>::spawn(authority, 1, 64);
    ApprovalConsole::new(store, "human")
}

async fn first_line_after(net: &MemoryNetwork, addr: std::net::SocketAddr, send: &str) -> String {
    let stream = net.connect(addr).await.expect("connect");
    let (read, mut write) = tokio::io::split(stream);
    write.write_all(send.as_bytes()).await.expect("send");
    let mut line = String::new();
    tokio::time::timeout(
        Duration::from_secs(5),
        BufReader::new(read).read_line(&mut line),
    )
    .await
    .expect("reply within timeout")
    .expect("read reply");
    line
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires the tokio runtime and the store event loop")]
async fn console_serves_over_the_granted_network_with_authentication() {
    let net = MemoryNetwork::new();
    let server =
        ApprovalConsoleServer::bind(&net, "127.0.0.1:0", console(), Some("secret".to_string()))
            .await
            .expect("bind on the in-memory network");
    let addr = server.local_addr();
    let shutdown = CancellationToken::new();
    let handle = server.spawn(shutdown.clone());

    assert_eq!(
        first_line_after(&net, addr, "AUTH wrong\n").await.trim(),
        "ERR authentication failed"
    );
    assert_eq!(
        first_line_after(&net, addr, "AUTH secret\n").await.trim(),
        "OK authenticated"
    );

    // 別のネットワークからは届かない
    let other = MemoryNetwork::new();
    assert_eq!(
        other.connect(addr).await.err().map(|e| e.kind()),
        Some(ErrorKind::ConnectionRefused)
    );

    shutdown.cancel();
    handle.await.expect("server task ends");
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires the tokio runtime and the store event loop")]
async fn console_refuses_non_loopback_addresses_before_touching_the_network() {
    let net = MemoryNetwork::new();
    let err = ApprovalConsoleServer::bind(&net, "0.0.0.0:0", console(), None)
        .await
        .expect_err("non-loopback must be refused");
    assert_eq!(err.kind(), ErrorKind::PermissionDenied);
}
