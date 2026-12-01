//! ループバック限定の対話型承認コンソール（ADR-0010 / ADR-0036）。
//!
//! 外部 MCP クライアントが接続中でも、別ペインから `ShadowBranch` の差分確認・承認・却下ができる。
//! 通信は起動時に渡されたネットワークの Capability（`penumbra_transport::StreamNetwork`）を通じて行い、
//! ホストのソケットを直接開かない（ADR-0050）。

use penumbra_capability::attestation::ApprovalSigner;
use penumbra_capability::env::Entropy;
use penumbra_core::core_types::{DiffKind, StateDomain};
use penumbra_core::runtime_model::{
    BranchId, BranchStatus, DispatchOutcome, EffectId, Snapshot, StoreEvent,
};
use penumbra_store::StoreHandle;
use penumbra_transport::{BoxedStream, StreamListener, StreamNetwork};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::io;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

/// 対話型承認コンソールが受け付けるコマンド。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConsoleCommand {
    Help,
    Status,
    List,
    Inspect { branch_prefix: Option<String> },
    Approve { branch_prefix: Option<String> },
    Reject { branch_prefix: Option<String> },
    CancelEffect { effect_id: EffectId },
    Quit,
}

/// 1コマンド実行の結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleExecutionResult {
    pub output: String,
    pub should_quit: bool,
}

/// コンソールのヘルプメッセージを返す。
pub fn console_help_text() -> &'static str {
    "Commands:\n\
     \x20 help | ?                  Show this help\n\
     \x20 status                    Show Main revision and active ShadowBranch count\n\
     \x20 list | ls                 List all active/frozen ShadowBranches\n\
     \x20 inspect | diff [prefix]   Inspect diff and risk factors (auto-selects if 1 branch)\n\
     \x20 approve | a [prefix]      Approve frozen/active ShadowBranch and commit to Main\n\
     \x20 reject | r [prefix]       Reject ShadowBranch and roll back at zero cost\n\
     \x20 cancel <effect_uuid>      Cancel a running async Effect by UUID\n\
     \x20 quit | exit | q           Disconnect from approval console"
}

/// 入力文字列を純粋に `ConsoleCommand` へパースする。
pub fn parse_console_command(line: &str) -> Result<ConsoleCommand, String> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    let Some((&cmd, rest)) = parts.split_first() else {
        return Err("empty command; type 'help' for usage".to_string());
    };

    let cmd_lower = cmd.to_ascii_lowercase();
    match cmd_lower.as_str() {
        "help" | "?" => Ok(ConsoleCommand::Help),
        "status" => Ok(ConsoleCommand::Status),
        "list" | "ls" => Ok(ConsoleCommand::List),
        "inspect" | "diff" => Ok(ConsoleCommand::Inspect {
            branch_prefix: rest.first().map(|s| (*s).to_string()),
        }),
        "approve" | "a" => Ok(ConsoleCommand::Approve {
            branch_prefix: rest.first().map(|s| (*s).to_string()),
        }),
        "reject" | "r" => Ok(ConsoleCommand::Reject {
            branch_prefix: rest.first().map(|s| (*s).to_string()),
        }),
        "cancel" => {
            let Some(&raw_uuid) = rest.first() else {
                return Err("usage: cancel <effect_uuid>".to_string());
            };
            let uuid = Uuid::parse_str(raw_uuid)
                .map_err(|e| format!("invalid effect UUID '{raw_uuid}': {e}"))?;
            Ok(ConsoleCommand::CancelEffect {
                effect_id: EffectId(uuid),
            })
        }
        "quit" | "exit" | "q" => Ok(ConsoleCommand::Quit),
        other => Err(format!("unknown command '{other}'; type 'help' for usage")),
    }
}

/// プレフィックスまたは単一候補から対象の `BranchId` を一意に解決する。
pub fn resolve_branch_id(
    all_branches: &[BranchId],
    awaiting_branches: &[BranchId],
    query: Option<&str>,
) -> Result<BranchId, String> {
    if let Some(prefix) = query {
        let needle = prefix.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return resolve_branch_id(all_branches, awaiting_branches, None);
        }
        let matches: Vec<BranchId> = all_branches
            .iter()
            .copied()
            .filter(|id| id.0.to_string().starts_with(&needle))
            .collect();
        match matches.len() {
            0 => Err(format!("no shadow branch matching prefix '{prefix}'")),
            1 => Ok(matches[0]),
            n => Err(format!(
                "ambiguous branch prefix '{prefix}' matched {n} branches; provide more characters"
            )),
        }
    } else if awaiting_branches.len() == 1 {
        Ok(awaiting_branches[0])
    } else if awaiting_branches.is_empty() && all_branches.len() == 1 {
        Ok(all_branches[0])
    } else if all_branches.is_empty() {
        Err("no active shadow branches".to_string())
    } else {
        Err("multiple shadow branches exist; specify a branch id prefix".to_string())
    }
}

/// `Snapshot` 内の全 `ShadowBranch` 一覧を人間向けに整形する。
pub fn format_branch_list<D: StateDomain>(snap: &Snapshot<D>) -> String {
    let mut out = format!(
        "Domain={} | Main Rev={} | ShadowBranches={}\n",
        D::domain_name(),
        snap.revision.0,
        snap.shadow_branches.len()
    );
    if snap.shadow_branches.is_empty() {
        out.push_str("  (no active or awaiting shadow branches)\n");
        return out;
    }

    for (bid, branch) in &snap.shadow_branches {
        let full = bid.0.to_string();
        let short = &full[..8];
        let risk = branch
            .escalation
            .as_ref()
            .map(|r| r.effective_score)
            .or_else(|| branch.pending_effect.as_ref().map(|p| p.risk_score));
        let risk_label = risk.map_or_else(|| "-".to_string(), |s| format!("{s}/100"));
        let effect_label = branch
            .pending_effect
            .as_ref()
            .map_or_else(|| "-".to_string(), |p| p.summary.clone());

        let _ = writeln!(
            out,
            "  [{short}] status={:?} agent={} base_rev={} diffs={} risk={} pending={}",
            branch.status,
            branch.agent_id,
            branch.base_revision.0,
            branch.diff.entries.len(),
            risk_label,
            effect_label
        );
    }
    out
}

/// 指定 `BranchId` の差分・リスク要因・承認待ち `Effect` 詳細を整形する。
pub fn format_branch_detail<D: StateDomain>(
    snap: &Snapshot<D>,
    branch_id: BranchId,
) -> Result<String, String> {
    let branch = snap
        .shadow_branches
        .get(&branch_id)
        .ok_or_else(|| format!("branch {} not found", branch_id.0))?;

    let mut out = String::new();
    if branch.status == BranchStatus::AwaitingApproval {
        out.push_str("=== SECURE CHROME: AWAITING HUMAN APPROVAL ===\n");
    } else {
        out.push_str("=== SHADOW BRANCH DETAIL ===\n");
    }

    let _ = writeln!(
        out,
        "Branch: {} | Agent: {} | Status: {:?} | Base Rev: {}",
        branch.branch_id.0, branch.agent_id, branch.status, branch.base_revision.0
    );
    let _ = writeln!(
        out,
        "Queued Reversible Actions: {}",
        branch.action_log.len()
    );

    if let Some(esc) = &branch.escalation {
        let _ = writeln!(
            out,
            "Risk Assessment: score={}/100 decision={:?}",
            esc.effective_score, esc.decision
        );
        for factor in &esc.factors {
            let _ = writeln!(out, "  * {factor:?}");
        }
    }

    if let Some(pending) = &branch.pending_effect {
        let _ = writeln!(
            out,
            "Pending Effect: id={} risk={}/100 summary=\"{}\"",
            pending.effect_id.0, pending.risk_score, pending.summary
        );
    }

    let _ = writeln!(
        out,
        "Semantic Diff ({} entries):",
        branch.diff.entries.len()
    );
    if branch.diff.entries.is_empty() {
        out.push_str("  (no state changes)\n");
    } else {
        for entry in &branch.diff.entries {
            let marker = match entry.kind {
                DiffKind::Added => "+",
                DiffKind::Modified => "~",
                DiffKind::Removed => "-",
            };
            let before = entry.before.as_deref().unwrap_or("<none>");
            let after = entry.after.as_deref().unwrap_or("<none>");
            let _ = writeln!(out, "  [{marker}] {}: {before} -> {after}", entry.path);
        }
    }

    Ok(out)
}

/// `StoreEvent` をコンソール通知向けの1行メッセージへ整形する。
pub fn format_store_event(event: &StoreEvent) -> String {
    match event {
        StoreEvent::StateCommitted {
            revision,
            origin_label,
            action_name,
        } => format!(
            "StateCommitted rev={} origin={origin_label} action={action_name}",
            revision.0
        ),
        StoreEvent::ShadowUpdated {
            branch_id,
            agent_id,
            base_revision,
            diff,
        } => format!(
            "ShadowUpdated branch={} agent={agent_id} base_rev={} diffs={}",
            &branch_id.0.to_string()[..8],
            base_revision.0,
            diff.entries.len()
        ),
        StoreEvent::ApprovalRequired {
            branch_id,
            agent_id,
            effect_id,
            risk_score,
            risk_factors,
            summary,
            diff,
        } => format!(
            "SECURE CHROME APPROVAL REQUIRED branch={} agent={agent_id} effect={} risk={risk_score}/100 factors={} diffs={} summary=\"{summary}\"",
            &branch_id.0.to_string()[..8],
            effect_id.map_or_else(|| "none".to_string(), |e| e.0.to_string()),
            risk_factors.len(),
            diff.entries.len()
        ),
        StoreEvent::BranchRebased {
            branch_id,
            new_base_revision,
            replayed_actions,
        } => format!(
            "BranchRebased branch={} new_base_rev={} replayed={replayed_actions}",
            &branch_id.0.to_string()[..8],
            new_base_revision.0
        ),
        StoreEvent::BranchConflicted {
            branch_id,
            agent_id,
            reason,
        } => format!(
            "BranchConflicted branch={} agent={agent_id} reason=\"{reason}\"",
            &branch_id.0.to_string()[..8]
        ),
        StoreEvent::BranchApproved {
            branch_id,
            new_revision,
            dispatched_effect,
        } => format!(
            "BranchApproved branch={} new_rev={} effect={}",
            &branch_id.0.to_string()[..8],
            new_revision.0,
            dispatched_effect.map_or_else(|| "none".to_string(), |e| e.0.to_string())
        ),
        StoreEvent::BranchRejected { branch_id } => {
            format!("BranchRejected branch={}", &branch_id.0.to_string()[..8])
        }
        StoreEvent::EffectCompleted {
            effect_id,
            new_revision,
        } => format!(
            "EffectCompleted effect={} new_rev={}",
            effect_id.0, new_revision.0
        ),
        StoreEvent::EffectFailed { effect_id, error } => {
            format!("EffectFailed effect={} error=\"{error}\"", effect_id.0)
        }
        StoreEvent::RiskDenied {
            agent_id,
            action_name,
            risk_score,
            reason,
        } => format!(
            "RiskDenied agent={agent_id} action={action_name} risk={risk_score}/100 reason=\"{reason}\""
        ),
    }
}

/// 対話型人間承認コンソール本体（`OsCoreStore` に対して差分確認・Approve・Reject を実行）。
pub struct ApprovalConsole<D: StateDomain> {
    store: StoreHandle<D>,
    approver_user_id: String,
    /// `Irreversible` な Effect の承認に使う承認者の署名デバイス（ADR-0041）。
    signer: Option<std::sync::Arc<dyn ApprovalSigner>>,
}

impl<D: StateDomain> std::fmt::Debug for ApprovalConsole<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApprovalConsole")
            .field("domain", &D::domain_name())
            .field("approver_user_id", &self.approver_user_id)
            .field("signer", &self.signer)
            .finish_non_exhaustive()
    }
}

impl<D: StateDomain> Clone for ApprovalConsole<D> {
    fn clone(&self) -> Self {
        Self {
            store: self.store.clone(),
            approver_user_id: self.approver_user_id.clone(),
            signer: self.signer.clone(),
        }
    }
}

impl<D: StateDomain> ApprovalConsole<D> {
    pub fn new(store: StoreHandle<D>, approver_user_id: impl Into<String>) -> Self {
        Self {
            store,
            approver_user_id: approver_user_id.into(),
            signer: None,
        }
    }

    /// 承認者の署名デバイスを設定する。設定しない場合、`Irreversible` な Effect を含む
    /// ブランチの承認は `AttestationRequired` で拒否される（ADR-0041）。
    #[must_use]
    pub fn with_signer(mut self, signer: std::sync::Arc<dyn ApprovalSigner>) -> Self {
        self.signer = Some(signer);
        self
    }

    fn collect_branch_ids(snap: &Snapshot<D>) -> (Vec<BranchId>, Vec<BranchId>) {
        let mut all = Vec::with_capacity(snap.shadow_branches.len());
        let mut awaiting = Vec::new();
        for (id, branch) in &snap.shadow_branches {
            all.push(*id);
            if branch.status == BranchStatus::AwaitingApproval {
                awaiting.push(*id);
            }
        }
        (all, awaiting)
    }

    /// パース済みコマンドを実行し、コンソール出力文字列を返す。
    pub async fn execute_command(&self, cmd: ConsoleCommand) -> ConsoleExecutionResult {
        match cmd {
            ConsoleCommand::Help => ConsoleExecutionResult {
                output: format!("{}\n", console_help_text()),
                should_quit: false,
            },
            ConsoleCommand::Status => {
                let snap = self.store.snapshot();
                let awaiting = snap
                    .shadow_branches
                    .values()
                    .filter(|b| b.status == BranchStatus::AwaitingApproval)
                    .count();
                ConsoleExecutionResult {
                    output: format!(
                        "Domain={} | Main Rev={} | ShadowBranches={} (awaiting_approval={awaiting})\n",
                        D::domain_name(),
                        snap.revision.0,
                        snap.shadow_branches.len()
                    ),
                    should_quit: false,
                }
            }
            ConsoleCommand::List => {
                let snap = self.store.snapshot();
                ConsoleExecutionResult {
                    output: format_branch_list(&snap),
                    should_quit: false,
                }
            }
            ConsoleCommand::Inspect { branch_prefix } => {
                let snap = self.store.snapshot();
                let (all, awaiting) = Self::collect_branch_ids(&snap);
                let output = match resolve_branch_id(&all, &awaiting, branch_prefix.as_deref()) {
                    Ok(bid) => format_branch_detail(&snap, bid)
                        .unwrap_or_else(|err| format!("ERROR: {err}\n")),
                    Err(err) => format!("ERROR: {err}\n"),
                };
                ConsoleExecutionResult {
                    output,
                    should_quit: false,
                }
            }
            ConsoleCommand::Approve { branch_prefix } => {
                let snap = self.store.snapshot();
                let (all, awaiting) = Self::collect_branch_ids(&snap);
                let bid = match resolve_branch_id(&all, &awaiting, branch_prefix.as_deref()) {
                    Ok(id) => id,
                    Err(err) => {
                        return ConsoleExecutionResult {
                            output: format!("ERROR: {err}\n"),
                            should_quit: false,
                        };
                    }
                };
                let expected_rev = snap.shadow_branches.get(&bid).map(|b| b.base_revision);
                let approved = match &self.signer {
                    Some(signer) => {
                        self.store
                            .approve_branch_with_signer(
                                self.approver_user_id.clone(),
                                bid,
                                expected_rev,
                                signer.as_ref(),
                            )
                            .await
                    }
                    None => {
                        self.store
                            .approve_branch(self.approver_user_id.clone(), bid, expected_rev)
                            .await
                    }
                };
                let output = match approved {
                    Ok(DispatchOutcome::Approved {
                        branch_id,
                        revision,
                        dispatched_effect,
                    }) => format!(
                        "APPROVED branch={} -> committed Main Rev={} dispatched_effect={}\n",
                        branch_id.0,
                        revision.0,
                        dispatched_effect.map_or_else(|| "none".to_string(), |e| e.0.to_string())
                    ),
                    Ok(_) => "OK: branch approved\n".to_string(),
                    Err(err) => format!("ERROR: {err}\n"),
                };
                ConsoleExecutionResult {
                    output,
                    should_quit: false,
                }
            }
            ConsoleCommand::Reject { branch_prefix } => {
                let snap = self.store.snapshot();
                let (all, awaiting) = Self::collect_branch_ids(&snap);
                let bid = match resolve_branch_id(&all, &awaiting, branch_prefix.as_deref()) {
                    Ok(id) => id,
                    Err(err) => {
                        return ConsoleExecutionResult {
                            output: format!("ERROR: {err}\n"),
                            should_quit: false,
                        };
                    }
                };
                let output = match self
                    .store
                    .reject_branch(self.approver_user_id.clone(), bid)
                    .await
                {
                    Ok(DispatchOutcome::Rejected { branch_id }) => {
                        format!(
                            "REJECTED branch={} -> rolled back at zero cost\n",
                            branch_id.0
                        )
                    }
                    Ok(_) => "OK: branch approved\n".to_string(),
                    Err(err) => format!("ERROR: {err}\n"),
                };
                ConsoleExecutionResult {
                    output,
                    should_quit: false,
                }
            }
            ConsoleCommand::CancelEffect { effect_id } => {
                let output = match self.store.cancel_effect(effect_id).await {
                    Ok(DispatchOutcome::EffectCancelled {
                        effect_id,
                        was_running,
                    }) => format!("CANCEL effect={} was_running={was_running}\n", effect_id.0),
                    Ok(_) => "OK: branch approved\n".to_string(),
                    Err(err) => format!("ERROR: {err}\n"),
                };
                ConsoleExecutionResult {
                    output,
                    should_quit: false,
                }
            }
            ConsoleCommand::Quit => ConsoleExecutionResult {
                output: "Closing approval console.\n".to_string(),
                should_quit: true,
            },
        }
    }

    /// 任意の非同期入出力ストリーム（ローカル stdin/stdout や TCP ソケット）上で対話ループを駆動する。
    pub async fn serve_stream<R, W>(
        &self,
        reader: R,
        mut writer: W,
        shutdown: CancellationToken,
    ) -> io::Result<()>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut lines = BufReader::new(reader).lines();
        let mut events = self.store.subscribe_events();

        let snap = self.store.snapshot();
        let banner = format!(
            "Penumbra Secure Chrome Approval Console (domain={}, user={})\nType 'help' for commands.\n{}",
            D::domain_name(),
            self.approver_user_id,
            format_branch_list(&snap)
        );
        writer.write_all(banner.as_bytes()).await?;
        writer.write_all(b"penumbra> ").await?;
        writer.flush().await?;

        loop {
            tokio::select! {
                () = shutdown.cancelled() => {
                    writer.write_all(b"\nServer shutting down.\n").await?;
                    writer.flush().await?;
                    break;
                }
                line_res = lines.next_line() => {
                    match line_res? {
                        None => break,
                        Some(raw) => {
                            let trimmed = raw.trim();
                            if trimmed.is_empty() {
                                writer.write_all(b"penumbra> ").await?;
                                writer.flush().await?;
                                continue;
                            }
                            let res = match parse_console_command(trimmed) {
                                Ok(cmd) => self.execute_command(cmd).await,
                                Err(err) => ConsoleExecutionResult {
                                    output: format!("ERROR: {err}\n"),
                                    should_quit: false,
                                },
                            };
                            writer.write_all(res.output.as_bytes()).await?;
                            if res.should_quit {
                                writer.flush().await?;
                                break;
                            }
                            writer.write_all(b"penumbra> ").await?;
                            writer.flush().await?;
                        }
                    }
                }
                ev_res = events.recv() => {
                    match ev_res {
                        Ok(ev) => {
                            let line = format!("\n[EVENT] {}\npenumbra> ", format_store_event(&ev));
                            writer.write_all(line.as_bytes()).await?;
                            writer.flush().await?;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            let line = format!("\n[EVENT] (skipped {skipped} events)\npenumbra> ");
                            writer.write_all(line.as_bytes()).await?;
                            writer.flush().await?;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }

        Ok(())
    }
}

/// `--mcp-stdio` と並行起動するローカルループバック専用の認証付き承認コンソールサーバー。
pub struct ApprovalConsoleServer<D: StateDomain> {
    listener: Box<dyn StreamListener>,
    local_addr: SocketAddr,
    console: ApprovalConsole<D>,
    auth_token: Option<String>,
}

impl<D: StateDomain> std::fmt::Debug for ApprovalConsoleServer<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApprovalConsoleServer")
            .field("local_addr", &self.local_addr)
            .field("auth_enabled", &self.auth_token.is_some())
            .finish_non_exhaustive()
    }
}

impl<D: StateDomain> ApprovalConsoleServer<D> {
    /// `network` を通じて、ループバックアドレス限定で承認コンソールサーバーをバインドする。
    /// 非ループバックアドレスが指定された場合は `PermissionDenied` を返し外部公開を防ぐ。
    pub async fn bind(
        network: &dyn StreamNetwork,
        bind_addr: &str,
        console: ApprovalConsole<D>,
        auth_token: Option<String>,
    ) -> io::Result<Self> {
        let addr: SocketAddr = bind_addr.parse().map_err(|e| {
            io::Error::new(io::ErrorKind::InvalidInput, format!("invalid addr: {e}"))
        })?;
        if !addr.ip().is_loopback() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("approval console must bind to a loopback address only (got {addr})"),
            ));
        }

        let listener = network.listen(addr).await?;
        let local_addr = listener.local_addr();
        Ok(Self {
            listener,
            local_addr,
            console,
            auth_token,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn auth_token(&self) -> Option<&str> {
        self.auth_token.as_deref()
    }

    /// 接続認証用の一時ランダムトークンを生成する。
    /// 接続用の一時トークン（256 ビット、16 進 64 文字）を `entropy` から作る（ADR-0048）。
    pub fn generate_ephemeral_token(entropy: &dyn Entropy) -> String {
        let mut bytes = [0u8; 32];
        entropy.fill(&mut bytes);
        bytes.iter().fold(String::with_capacity(64), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
    }

    /// バックグラウンドでクライアント接続を受け付けるタスクを起動する。
    pub fn spawn(self, shutdown: CancellationToken) -> JoinHandle<()> {
        tokio::spawn(async move {
            info!(addr = %self.local_addr, "ApprovalConsoleServer listening on loopback");
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => {
                        info!("ApprovalConsoleServer shutting down");
                        break;
                    }
                    accept_res = self.listener.accept() => {
                        match accept_res {
                            Ok((stream, peer)) => {
                                let console = self.console.clone();
                                let expected_token = self.auth_token.clone();
                                let conn_cancel = shutdown.child_token();
                                tokio::spawn(async move {
                                    if let Err(err) = handle_tcp_client(stream, console, expected_token, conn_cancel).await {
                                        warn!(peer = %peer, error = %err, "Approval console client session ended with error");
                                    }
                                });
                            }
                            Err(err) => {
                                warn!(error = %err, "Failed to accept approval console connection");
                            }
                        }
                    }
                }
            }
        })
    }
}

async fn handle_tcp_client<D: StateDomain>(
    stream: BoxedStream,
    console: ApprovalConsole<D>,
    expected_token: Option<String>,
    shutdown: CancellationToken,
) -> io::Result<()> {
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);

    if let Some(expected) = expected_token {
        let mut auth_line = String::new();
        let read_res =
            tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut auth_line))
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "authentication timeout"))?;
        read_res?;
        let provided = auth_line.trim().strip_prefix("AUTH ").unwrap_or("");
        if !constant_time_str_eq(provided, &expected) {
            write_half.write_all(b"ERR authentication failed\n").await?;
            write_half.flush().await?;
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "invalid approval console auth token",
            ));
        }
        write_half.write_all(b"OK authenticated\n").await?;
        write_half.flush().await?;
    }

    console.serve_stream(reader, write_half, shutdown).await
}

/// 稼働中の `ApprovalConsoleServer` へ `network` を通じて接続するローカル CLI クライアント。
pub async fn run_console_client(
    network: &dyn StreamNetwork,
    addr: &str,
    auth_token: Option<&str>,
) -> io::Result<()> {
    let addr: SocketAddr = addr
        .parse()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("invalid addr: {e}")))?;
    let stream = network.connect(addr).await?;
    let (mut read_half, mut write_half) = tokio::io::split(stream);

    if let Some(token) = auth_token {
        write_half
            .write_all(format!("AUTH {token}\n").as_bytes())
            .await?;
        write_half.flush().await?;
    }

    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();

    let to_server = tokio::io::copy(&mut stdin, &mut write_half);
    let to_stdout = tokio::io::copy(&mut read_half, &mut stdout);

    tokio::select! {
        res = to_server => { res?; }
        res = to_stdout => { res?; }
    }
    stdout.flush().await?;
    Ok(())
}

fn constant_time_str_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
