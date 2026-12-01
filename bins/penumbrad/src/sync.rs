//! エッジ・クラウド同期のモード（`sync` feature、ADR-0053）。
//!
//! - `--sync-connect <addr>`（エッジ）: VFS のプライマリを動かし、クラウドへ複製する。
//!   `--vfs-root <dir>` を渡すと、そのディレクトリだけを許可したストレージで起動時にマウントする。
//!   クラウド AI のブランチを承認するため、ループバックの承認コンソールも開く。
//! - `--sync-listen <addr>`（クラウド）: VFS のレプリカを動かし、エッジからの複製を受け続ける。
//! - `--sync-fingerprint`: 身元を（なければ作って）読み、フィンガープリントを表示して終わる。
//!
//! どのモードも `--sync-identity <file>`（ノードの身元。なければ 0600 で作る）と、
//! 同期モードでは `--sync-peer <fingerprint>`（相手の証明書のピン留め）が必要。
//! 身元とストレージは封鎖の前に開き、封鎖では `--vfs-root` だけを読み書き可能にする。
//! 切断は自動で再接続する（ADR-0052）。

use crate::{arg_value, store_config};
use penumbra_capability::CapabilityAuthority;
use penumbra_capability::attestation::ApprovalSigner;
use penumbra_console::{ApprovalConsole, ApprovalConsoleServer};
use penumbra_core::replication::StoreRole;
use penumbra_hal::storage::HostDirectoryStorage;
use penumbra_hal_net::HostNetwork;
use penumbra_store::{OsCoreStore, StoreConfig, StoreHandle};
use penumbra_sync::{
    CloudListener, EdgeSync, Fingerprint, LinkStatus, NodeIdentity, ReconnectPolicy, SyncConfig,
};
use penumbra_vfs::{VfsAction, VfsContext, VfsDomain};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tracing::info;

/// レプリカの状態を表示する間隔。
const REPORT_INTERVAL: Duration = Duration::from_millis(250);

/// 同期モードの役割。
#[derive(Debug)]
enum Role {
    /// クラウド：`addr` で待ち受けるレプリカ。
    Listen { addr: SocketAddr },
    /// エッジ：`cloud` へ接続するプライマリ。
    Connect { cloud: SocketAddr, bind: SocketAddr },
    /// 身元のフィンガープリントを表示して終わる。
    ShowFingerprint,
}

/// 封鎖の前に用意した同期モードの設定。
#[derive(Debug)]
pub(crate) struct SyncSetup {
    role: Role,
    identity: NodeIdentity,
    peer: Option<Fingerprint>,
    /// エッジでマウントするディレクトリと、そこだけを許可したストレージ。
    vfs: Option<(PathBuf, HostDirectoryStorage)>,
}

fn parse_addr(args: &[String], flag: &str) -> Result<Option<SocketAddr>, String> {
    arg_value(args, flag)
        .map(|a| {
            a.parse()
                .map_err(|e| format!("{flag} {a}: {e} (use an IP address and port)"))
        })
        .transpose()
}

impl SyncSetup {
    /// 同期モードの引数を解釈し、身元を読み込む（なければ作る）。同期モードでなければ `None`。
    /// ファイルを開くので、封鎖より前に呼ぶ。
    pub(crate) fn from_args(args: &[String]) -> Result<Option<Self>, String> {
        let listen = parse_addr(args, "--sync-listen")?;
        let connect = parse_addr(args, "--sync-connect")?;
        let show = args.iter().any(|a| a == "--sync-fingerprint");
        let role = match (listen, connect, show) {
            (None, None, false) => return Ok(None),
            (Some(addr), None, false) => Role::Listen { addr },
            (None, Some(cloud), false) => {
                let default_bind = if cloud.is_ipv6() {
                    "[::]:0"
                } else {
                    "0.0.0.0:0"
                };
                let bind = parse_addr(args, "--sync-bind")?
                    .unwrap_or_else(|| default_bind.parse().expect("valid wildcard address"));
                Role::Connect { cloud, bind }
            }
            (None, None, true) => Role::ShowFingerprint,
            _ => {
                return Err(
                    "use only one of --sync-listen, --sync-connect and --sync-fingerprint".into(),
                );
            }
        };

        let identity_path = arg_value(args, "--sync-identity")
            .ok_or("--sync-identity <file> is required for sync (it is created if missing)")?;
        let (bytes, created) = penumbra_hal::secret::load_or_create(identity_path.as_ref(), || {
            NodeIdentity::generate()
                .map(|id| id.to_bytes())
                .map_err(|e| e.to_string())
        })
        .map_err(|e| format!("--sync-identity {identity_path}: {e}"))?;
        let identity = NodeIdentity::from_bytes(&bytes)
            .map_err(|e| format!("--sync-identity {identity_path}: {e}"))?;
        if created {
            info!(path = %identity_path, fingerprint = %identity.fingerprint(), "created a new sync identity");
        }

        let peer = arg_value(args, "--sync-peer")
            .map(|p| {
                p.parse::<Fingerprint>()
                    .map_err(|e| format!("--sync-peer: {e}"))
            })
            .transpose()?;
        if peer.is_none() && !matches!(role, Role::ShowFingerprint) {
            return Err("--sync-peer <fingerprint> is required: pin the other node's identity (print it with --sync-fingerprint)".into());
        }

        let vfs = match (&role, arg_value(args, "--vfs-root")) {
            (Role::Connect { .. }, Some(root)) => {
                let storage = HostDirectoryStorage::new(&root)
                    .map_err(|e| format!("--vfs-root {root}: {e}"))?;
                Some((storage.granted().to_path_buf(), storage))
            }
            (_, Some(_)) => return Err("--vfs-root is only used with --sync-connect".into()),
            (_, None) => None,
        };

        Ok(Some(Self {
            role,
            identity,
            peer,
            vfs,
        }))
    }

    /// `--sync-fingerprint` なら表示して `true`。
    pub(crate) fn show_fingerprint(&self) -> bool {
        if matches!(self.role, Role::ShowFingerprint) {
            println!("{}", self.identity.fingerprint());
            true
        } else {
            false
        }
    }

    /// 封鎖で読み書きを許可するパス（`--vfs-root` だけ）。
    pub(crate) fn read_write_paths(&self) -> Vec<PathBuf> {
        self.vfs.iter().map(|(root, _)| root.clone()).collect()
    }

    /// 同期モードを実行する。プロセスが止められるまで動き続ける。
    pub(crate) async fn run(
        self,
        user_id: String,
        approval_addr: String,
        signer: Option<Arc<dyn ApprovalSigner>>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let peer = self.peer.ok_or("--sync-peer is required")?;
        let config = SyncConfig::new(self.identity, peer);
        println!(
            "[Penumbra] sync identity {} (pinned peer {peer})",
            config.identity.fingerprint()
        );
        match self.role {
            Role::Listen { addr } => run_cloud(addr, config).await,
            Role::Connect { cloud, bind } => {
                run_edge(
                    cloud,
                    bind,
                    config,
                    self.vfs,
                    user_id,
                    approval_addr,
                    signer,
                )
                .await
            }
            Role::ShowFingerprint => Ok(()),
        }
    }
}

/// クラウド：レプリカを動かし、エッジからの接続を受け続ける。
async fn run_cloud(addr: SocketAddr, config: SyncConfig) -> Result<(), Box<dyn std::error::Error>> {
    let authority = Arc::new(CapabilityAuthority::new_ephemeral(
        "penumbra-cloud",
        penumbra_hal::env::system(),
    ));
    let (replica, _loop) = OsCoreStore::<VfsDomain>::spawn_with_config(
        authority,
        2,
        256,
        StoreConfig {
            role: StoreRole::Replica,
            ..StoreConfig::default()
        },
    );
    let listener = CloudListener::bind(&HostNetwork, addr, &config)?;
    println!("[Penumbra] sync listening on {}", listener.local_addr()?);
    let supervisor = listener.serve(replica.clone());
    report(supervisor.subscribe(), &replica).await;
    supervisor.shutdown().await;
    Ok(())
}

/// エッジ：プライマリを動かしてクラウドへ複製し、承認コンソールを開く。
async fn run_edge(
    cloud: SocketAddr,
    bind: SocketAddr,
    config: SyncConfig,
    vfs: Option<(PathBuf, HostDirectoryStorage)>,
    user_id: String,
    approval_addr: String,
    signer: Option<Arc<dyn ApprovalSigner>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let authority = Arc::new(CapabilityAuthority::new_ephemeral(
        "penumbra-edge",
        penumbra_hal::env::system(),
    ));
    let (root, context) = match vfs {
        Some((root, storage)) => (Some(root), VfsContext::with_storage(Arc::new(storage))),
        None => (None, VfsContext::default()),
    };
    let (store, _loop) = OsCoreStore::<VfsDomain>::spawn_with_context(
        authority.clone(),
        1,
        256,
        store_config(&user_id, signer.as_ref()),
        context,
    );
    if let Some(root) = root {
        store
            .dispatch_human(
                user_id.clone(),
                VfsAction::Mount {
                    root: root.to_string_lossy().into_owned(),
                },
            )
            .await?;
        println!("[Penumbra] mounting {}", root.display());
    }

    let mut console = ApprovalConsole::new(store.clone(), user_id);
    if let Some(signer) = signer {
        console = console.with_signer(signer);
    }
    let token = ApprovalConsoleServer::<VfsDomain>::generate_ephemeral_token(
        authority.environment().entropy.as_ref(),
    );
    let server =
        ApprovalConsoleServer::bind(&HostNetwork, &approval_addr, console, Some(token.clone()))
            .await?;
    let console_addr = server.local_addr();
    let shutdown = tokio_util::sync::CancellationToken::new();
    let console_task = server.spawn(shutdown.clone());
    println!(
        "[Penumbra] approval console on {console_addr}: penumbrad --approve-console {console_addr} --token {token}"
    );

    let supervisor = EdgeSync::supervise(
        Arc::new(HostNetwork),
        bind,
        cloud,
        config,
        store.clone(),
        ReconnectPolicy::default(),
    );
    println!("[Penumbra] syncing to {cloud}");
    report(supervisor.subscribe(), &store).await;
    supervisor.shutdown().await;
    shutdown.cancel();
    let _ = console_task.await;
    Ok(())
}

/// リンクの状態と VFS の状態が変わるたびに 1 行表示する。リンクの監視が終わるまで続く。
async fn report(mut link: watch::Receiver<LinkStatus>, store: &StoreHandle<VfsDomain>) {
    let mut last_link = None;
    let mut last_state = None;
    let mut tick = tokio::time::interval(REPORT_INTERVAL);
    loop {
        let status = link.borrow_and_update().clone();
        if last_link.as_ref() != Some(&status) {
            println!(
                "[Penumbra] sync link {:?} sessions={}",
                status.state, status.sessions
            );
            last_link = Some(status);
        }
        let snapshot = store.snapshot();
        let state = (snapshot.revision.0, snapshot.main_computed.file_count);
        if last_state != Some(state) {
            println!("[Penumbra] vfs revision={} files={}", state.0, state.1);
            last_state = Some(state);
        }
        tokio::select! {
            changed = link.changed() => if changed.is_err() { return },
            _ = tick.tick() => {}
        }
    }
}
