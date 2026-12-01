//! プロセス内のバイトストリームネットワーク（テスト・シミュレーション用、OS を使わない）。
//!
//! 待ち受けアドレスごとに接続キューを持ち、接続は `tokio::io::duplex` の両端で結ぶ。
//! ポート 0 で待ち受けると、49152 以降の未使用ポートを割り当てる。

use crate::{BoxFuture, BoxedStream, StreamListener, StreamNetwork};
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use tokio::io::DuplexStream;
use tokio::sync::mpsc;

/// 1 接続あたりのバッファ（片方向）。
const DUPLEX_BUFFER_BYTES: usize = 64 * 1024;
/// 受け入れ待ちの接続数の上限。
const BACKLOG: usize = 64;
/// 自動割り当てを始めるポート。
const FIRST_EPHEMERAL_PORT: u16 = 49152;

type Pending = (DuplexStream, SocketAddr);

#[derive(Debug)]
struct Registry {
    listeners: HashMap<SocketAddr, mpsc::Sender<Pending>>,
    next_port: u16,
}

impl Registry {
    fn in_use(&self, addr: SocketAddr) -> bool {
        self.listeners.get(&addr).is_some_and(|tx| !tx.is_closed())
    }

    /// `ip` の未使用ポートを割り当てる。
    fn allocate(&mut self, ip: IpAddr) -> io::Result<SocketAddr> {
        for _ in FIRST_EPHEMERAL_PORT..=u16::MAX {
            let port = self.next_port;
            self.next_port = if port == u16::MAX {
                FIRST_EPHEMERAL_PORT
            } else {
                port + 1
            };
            let addr = SocketAddr::new(ip, port);
            if !self.in_use(addr) {
                return Ok(addr);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "no free in-memory port",
        ))
    }
}

/// プロセス内のネットワーク。`Clone` したものは同じネットワークを共有する。
#[derive(Debug, Clone)]
pub struct MemoryNetwork {
    registry: Arc<Mutex<Registry>>,
}

impl Default for MemoryNetwork {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryNetwork {
    #[must_use]
    pub fn new() -> Self {
        Self {
            registry: Arc::new(Mutex::new(Registry {
                listeners: HashMap::new(),
                next_port: FIRST_EPHEMERAL_PORT,
            })),
        }
    }

    fn registry(&self) -> std::sync::MutexGuard<'_, Registry> {
        self.registry.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn bind(&self, addr: SocketAddr) -> io::Result<MemoryListener> {
        let mut registry = self.registry();
        let addr = if addr.port() == 0 {
            registry.allocate(addr.ip())?
        } else if registry.in_use(addr) {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("{addr} is already in use"),
            ));
        } else {
            addr
        };
        let (tx, rx) = mpsc::channel(BACKLOG);
        registry.listeners.insert(addr, tx);
        Ok(MemoryListener {
            addr,
            incoming: tokio::sync::Mutex::new(rx),
        })
    }

    fn dial(&self, addr: SocketAddr) -> io::Result<BoxedStream> {
        let mut registry = self.registry();
        let refused = || {
            io::Error::new(
                io::ErrorKind::ConnectionRefused,
                format!("nothing is listening on {addr}"),
            )
        };
        let tx = registry
            .listeners
            .get(&addr)
            .filter(|tx| !tx.is_closed())
            .cloned()
            .ok_or_else(refused)?;
        let local_ip = if addr.ip().is_loopback() {
            addr.ip()
        } else {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        };
        let local = registry.allocate(local_ip)?;
        drop(registry);

        let (client, server) = tokio::io::duplex(DUPLEX_BUFFER_BYTES);
        tx.try_send((server, local)).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("the backlog of {addr} is full"),
            ),
            mpsc::error::TrySendError::Closed(_) => refused(),
        })?;
        Ok(Box::new(client))
    }
}

impl StreamNetwork for MemoryNetwork {
    fn listen(&self, addr: SocketAddr) -> BoxFuture<'_, io::Result<Box<dyn StreamListener>>> {
        let result = self
            .bind(addr)
            .map(|l| Box::new(l) as Box<dyn StreamListener>);
        Box::pin(async move { result })
    }

    fn connect(&self, addr: SocketAddr) -> BoxFuture<'_, io::Result<BoxedStream>> {
        let result = self.dial(addr);
        Box::pin(async move { result })
    }
}

/// `MemoryNetwork` の待ち受け。破棄するとアドレスが解放され、以降の接続は拒否される。
#[derive(Debug)]
pub struct MemoryListener {
    addr: SocketAddr,
    incoming: tokio::sync::Mutex<mpsc::Receiver<Pending>>,
}

impl StreamListener for MemoryListener {
    fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    fn accept(&self) -> BoxFuture<'_, io::Result<(BoxedStream, SocketAddr)>> {
        Box::pin(async move {
            let mut incoming = self.incoming.lock().await;
            match incoming.recv().await {
                Some((stream, peer)) => Ok((Box::new(stream) as BoxedStream, peer)),
                None => Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "the in-memory listener is closed",
                )),
            }
        })
    }
}
