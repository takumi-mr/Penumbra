//! Penumbra の OS シェル：ミニアプリと、その 2 つの実行形態。
//! どちらも最初に起動画面（`boot`）を表示してから、複数のミニアプリを並べた画面（`workspace`）に移る。
//!
//! - `run_mini_app_window`: `winit` ウィンドウ（X11 / Wayland / Windows / macOS 上の開発用）。
//! - `kms::run_mini_app_kms`: DRM/KMS 全画面出力と libinput の物理入力（Linux、ADR-0042）。

pub mod boot;
pub mod cursor;
pub mod input;
#[cfg(target_os = "linux")]
pub mod kms;
pub mod workspace;

use crate::boot::{BOOT_SPLASH_DURATION, BootSplash};
use crate::input::ShellKey;
use crate::workspace::{MiniAppWorkspace, WorkspaceOutcome};
use penumbra_capability::attestation::{ApprovalSigner, DeviceRegistry};
use penumbra_capability::{
    CapabilityAuthority, CapabilityManifest, CapabilityToken, SideEffectLevel,
};
use penumbra_compositor::gpu_compositor::{CompositorError, DirtyFrameTracker, GpuCompositor};
use penumbra_core::runtime_model::{BranchId, BranchStatus, DispatchOutcome, Snapshot, StoreError};
use penumbra_demo::{WorkspaceAction, WorkspaceDomain};
use penumbra_scene::boot_screen::boot_screen_frame;
use penumbra_scene::layout_engine::{HitTestResult, RetainedLayoutEngine};
use penumbra_store::workers::McpReadView;
use penumbra_store::{OsCoreStore, StoreConfig, StoreHandle};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, KeyEvent, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{Window, WindowId};

/// ポインタ入力やショートカット操作から変換されるミニアプリの高レベル操作コマンド。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MiniAppCommand {
    HumanAction(WorkspaceAction),
    ApproveBranch(BranchId),
    RejectBranch(BranchId),
    TriggerAiDraft,
    TriggerAiPublish,
    BlockedBySecureChrome { hit_node_id: Option<String> },
    IgnoredDisabled { node_id: String },
    IgnoredShadowPreview { node_id: String },
    NoHit,
}

/// ミニアプリセッションの純粋な入力シーケンス・ステータスメタデータ（Miri 検証対象）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MiniAppSessionState {
    pub next_task_seq: u32,
    pub next_release_seq: u32,
    pub last_status: String,
}

/// 不変条件 4 (`Secure Chrome` 排他入力ルーティング) に従い、
/// `RetainedLayoutEngine::hit_test_interactive` の結果を安全な操作コマンドへ変換する純粋関数。
///
/// - 承認待ち状態 (`snap.has_pending_approval()`) では Layer 2 (`kernel:btn_approve` / `kernel:btn_reject`)
///   以外のクリックをすべて `BlockedBySecureChrome` として遮断し、背後の Layer 0 / Layer 1 へのクリック透過を防ぐ。
/// - 承認待ちでない状態では Layer 0 の有効ボタンのみ `HumanAction` へ変換し、Layer 1 (`ShadowOverlay`) はプレビュー専用とする。
pub fn route_pointer_click(
    hit: Option<&HitTestResult>,
    snap: &Snapshot<WorkspaceDomain>,
    session: &mut MiniAppSessionState,
) -> MiniAppCommand {
    if snap.has_pending_approval() {
        let Some(pending_branch_id) = snap
            .shadow_branches
            .values()
            .find(|b| b.status == BranchStatus::AwaitingApproval)
            .map(|b| b.branch_id)
        else {
            return MiniAppCommand::BlockedBySecureChrome {
                hit_node_id: hit.map(|h| h.node_id.clone()),
            };
        };

        return match hit {
            Some(h) if h.layer_tag == 2 && h.enabled && h.node_id == "kernel:btn_approve" => {
                MiniAppCommand::ApproveBranch(pending_branch_id)
            }
            Some(h) if h.layer_tag == 2 && h.enabled && h.node_id == "kernel:btn_reject" => {
                MiniAppCommand::RejectBranch(pending_branch_id)
            }
            other => MiniAppCommand::BlockedBySecureChrome {
                hit_node_id: other.map(|h| h.node_id.clone()),
            },
        };
    }

    let Some(h) = hit else {
        return MiniAppCommand::NoHit;
    };

    if h.layer_tag == 1 {
        return MiniAppCommand::IgnoredShadowPreview {
            node_id: h.node_id.clone(),
        };
    }

    if !h.enabled {
        return MiniAppCommand::IgnoredDisabled {
            node_id: h.node_id.clone(),
        };
    }

    if h.layer_tag != 0 {
        return MiniAppCommand::NoHit;
    }

    match h.node_id.as_str() {
        "btn:workspace.inspect_summary" => {
            MiniAppCommand::HumanAction(WorkspaceAction::InspectSummary {})
        }
        "btn:workspace.add_task" => {
            session.next_task_seq = session.next_task_seq.saturating_add(1);
            let seq = session.next_task_seq;
            MiniAppCommand::HumanAction(WorkspaceAction::AddTask {
                id: format!("H-{seq}"),
                title: format!("Human UI task #{seq}"),
                priority: 2,
            })
        }
        "btn:workspace.toggle_task" => {
            let Some((id, task)) = snap.main_state.tasks.iter().next() else {
                return MiniAppCommand::IgnoredDisabled {
                    node_id: h.node_id.clone(),
                };
            };
            MiniAppCommand::HumanAction(WorkspaceAction::ToggleTask {
                id: id.clone(),
                completed: !task.completed,
            })
        }
        "btn:workspace.set_release_note" => {
            session.next_task_seq = session.next_task_seq.saturating_add(1);
            let seq = session.next_task_seq;
            MiniAppCommand::HumanAction(WorkspaceAction::SetReleaseNote {
                note: format!("Human release draft #{seq}"),
            })
        }
        "btn:workspace.set_lock" => {
            MiniAppCommand::HumanAction(WorkspaceAction::SetWorkspaceLock {
                locked: !snap.main_state.workspace_locked,
            })
        }
        "btn:workspace.publish_release" => {
            session.next_release_seq = session.next_release_seq.saturating_add(1);
            let seq = session.next_release_seq;
            MiniAppCommand::HumanAction(WorkspaceAction::PublishRelease {
                version: format!("1.0.{seq}"),
                target_endpoint: "https://release.penumbra.local".to_string(),
            })
        }
        _ => MiniAppCommand::NoHit,
    }
}

/// ミニアプリで人間の操作・承認に使うユーザー ID。
pub const HUMAN_UI_USER: &str = "human-ui";

/// ライブ `winit` ウィンドウとヘッドレス GPU 回帰テストの双方で共有されるミニアプリコントローラ。
#[derive(Debug)]
pub struct MiniAppRuntime {
    store: StoreHandle<WorkspaceDomain>,
    /// Secure Chrome での承認に使う署名デバイス（ADR-0041）。
    signer: Option<Arc<dyn ApprovalSigner>>,
    read_view: McpReadView<WorkspaceDomain>,
    authority: Arc<CapabilityAuthority>,
    agent_token: CapabilityToken,
    active_agent_branch: Option<BranchId>,
    session: MiniAppSessionState,
}

impl MiniAppRuntime {
    /// デモ用 `OsCoreStore` と AI エージェント向け `CapabilityToken` を初期化して起動する。
    /// Tokio ランタイムコンテキスト内で呼び出すこと。
    ///
    /// `signer` は承認者 `human-ui` の署名デバイスとして登録される。`None` の場合、
    /// AI の公開（`Irreversible`）は Secure Chrome で承認できない（ADR-0041）。
    pub fn spawn_demo(signer: Option<Arc<dyn ApprovalSigner>>) -> (Self, JoinHandle<()>) {
        let authority = Arc::new(CapabilityAuthority::new_ephemeral(
            "penumbra-mini-app",
            penumbra_hal::env::system(),
        ));
        let mut approval_devices = DeviceRegistry::new();
        if let Some(signer) = &signer {
            approval_devices
                .register_signer(HUMAN_UI_USER, signer.as_ref())
                .expect("a fresh registry accepts the first device");
        }
        let (store, store_handle) = OsCoreStore::<WorkspaceDomain>::spawn_with_config(
            authority.clone(),
            1,
            256,
            StoreConfig {
                approval_devices,
                ..StoreConfig::default()
            },
        );
        let read_view = store.read_view();

        let manifest = CapabilityManifest {
            task_name: "Compositor Mini-App AI Session".to_string(),
            justification: "Demonstrate ShadowBranch diff hatching and Secure Chrome gate"
                .to_string(),
            requested_subject: "mini-app-ai".to_string(),
            requested_actions: BTreeSet::from([
                "workspace.inspect_summary".to_string(),
                "workspace.add_task".to_string(),
                "workspace.toggle_task".to_string(),
                "workspace.set_release_note".to_string(),
                "workspace.set_lock".to_string(),
                "workspace.publish_release".to_string(),
            ]),
            resource_prefix: "/workspace".to_string(),
            max_side_effect: SideEffectLevel::Irreversible,
            ttl_ms: 3_600_000,
            max_effect_budget: 100,
        };
        let agent_token = authority.approve_manifest(&manifest);

        let runtime = Self {
            store,
            signer,
            read_view,
            authority,
            agent_token,
            active_agent_branch: None,
            session: MiniAppSessionState {
                next_task_seq: 0,
                next_release_seq: 0,
                last_status: "Ready: [A] AI Draft  [P] AI Publish  [Click] Interact".to_string(),
            },
        };
        (runtime, store_handle)
    }

    pub fn read_view(&self) -> McpReadView<WorkspaceDomain> {
        self.read_view.clone()
    }

    pub fn store(&self) -> StoreHandle<WorkspaceDomain> {
        self.store.clone()
    }

    pub fn authority(&self) -> &Arc<CapabilityAuthority> {
        &self.authority
    }

    pub fn session(&self) -> &MiniAppSessionState {
        &self.session
    }

    pub fn active_agent_branch(&self) -> Option<BranchId> {
        self.active_agent_branch
    }

    /// 画面の下端に表示する 1 行（直前の操作の結果と、確定状態・AI のプレビューの要約）。
    /// 全画面（KMS）にはウィンドウタイトルがないため、同じ情報を画面に出す。
    pub fn status_line(&self) -> String {
        let snap = self.read_view.snapshot();
        let shadow = match snap.primary_shadow() {
            Some(b) if b.status == BranchStatus::AwaitingApproval => {
                format!(" | AWAITING APPROVAL ({} changes)", b.diff.entries.len())
            }
            Some(b) => format!(" | AI draft ({} changes)", b.diff.entries.len()),
            None => String::new(),
        };
        let lock = if snap.main_state.workspace_locked {
            "Locked"
        } else {
            "Unlocked"
        };
        format!(
            "{} | Rev {} | Tasks {}/{} | Releases {} | {lock}{shadow}",
            self.session.last_status,
            snap.revision.0,
            snap.main_computed.completed_tasks,
            snap.main_computed.total_tasks,
            snap.main_state.published_releases.len(),
        )
    }

    /// 現在の確定状態・`ShadowBranch`・`Secure Chrome` 状態を表すウィンドウタイトル文字列を組み立てる。
    pub fn window_title(&self) -> String {
        let snap = self.read_view.snapshot();
        let shadow_tag = match snap.primary_shadow() {
            Some(b) if b.status == BranchStatus::AwaitingApproval => {
                format!(" | SECURE CHROME ACTIVE ({} diffs)", b.diff.entries.len())
            }
            Some(b) => format!(" | Shadow Draft ({} diffs)", b.diff.entries.len()),
            None => String::new(),
        };
        let lock_tag = if snap.main_state.workspace_locked {
            "LOCKED"
        } else {
            "Unlocked"
        };
        format!(
            "Penumbra 3-Layer Compositor | Rev {} | Tasks {}/{} | Releases {} | {}{} | {}",
            snap.revision.0,
            snap.main_computed.completed_tasks,
            snap.main_computed.total_tasks,
            snap.main_state.published_releases.len(),
            lock_tag,
            shadow_tag,
            self.session.last_status
        )
    }

    /// `MiniAppCommand` を実行し、`OsCoreStore` の状態遷移・`ShadowBranch` 操作・承認反映を行う。
    pub async fn execute_command(&mut self, cmd: MiniAppCommand) -> Result<String, StoreError> {
        let status = match cmd {
            MiniAppCommand::HumanAction(action) => {
                let outcome = self.store.dispatch_human(HUMAN_UI_USER, action).await?;
                match outcome {
                    DispatchOutcome::ReadOnly { revision, .. } => {
                        format!("Main ReadOnly inspected at Rev {}", revision.0)
                    }
                    DispatchOutcome::CommittedToMain {
                        revision,
                        dispatched_effect,
                    } => {
                        format!(
                            "Human action committed at Rev {} (effect={})",
                            revision.0,
                            dispatched_effect.is_some()
                        )
                    }
                    other => format!("Human dispatch outcome: {other:?}"),
                }
            }
            MiniAppCommand::TriggerAiDraft => {
                self.session.next_task_seq = self.session.next_task_seq.saturating_add(1);
                let seq = self.session.next_task_seq;

                let note_out = self
                    .store
                    .dispatch_agent(
                        "mini-app-ai",
                        self.agent_token.clone(),
                        self.active_agent_branch,
                        WorkspaceAction::SetReleaseNote {
                            note: format!("AI release draft #{seq}"),
                        },
                    )
                    .await?;
                if let DispatchOutcome::IsolatedInShadow { branch_id, .. } = note_out {
                    self.active_agent_branch = Some(branch_id);
                }

                let task_out = self
                    .store
                    .dispatch_agent(
                        "mini-app-ai",
                        self.agent_token.clone(),
                        self.active_agent_branch,
                        WorkspaceAction::AddTask {
                            id: format!("AI-{seq}"),
                            title: format!("AI drafted checklist item #{seq}"),
                            priority: 2,
                        },
                    )
                    .await?;
                match task_out {
                    DispatchOutcome::IsolatedInShadow {
                        branch_id, diff, ..
                    } => {
                        self.active_agent_branch = Some(branch_id);
                        format!(
                            "AI ShadowBranch {} updated ({} diff entries, Main untouched)",
                            branch_id.0,
                            diff.entries.len()
                        )
                    }
                    other => format!("AI draft outcome: {other:?}"),
                }
            }
            MiniAppCommand::TriggerAiPublish => {
                self.session.next_release_seq = self.session.next_release_seq.saturating_add(1);
                let seq = self.session.next_release_seq;
                let out = self
                    .store
                    .dispatch_agent(
                        "mini-app-ai",
                        self.agent_token.clone(),
                        self.active_agent_branch,
                        WorkspaceAction::PublishRelease {
                            version: format!("1.{seq}.0"),
                            target_endpoint: "https://release.penumbra.local".to_string(),
                        },
                    )
                    .await?;
                match out {
                    DispatchOutcome::AwaitingApproval {
                        branch_id,
                        risk_score,
                        ..
                    } => {
                        self.active_agent_branch = Some(branch_id);
                        format!(
                            "Secure Chrome armed for branch {} (risk_score={risk_score}/100)",
                            branch_id.0
                        )
                    }
                    other => format!("AI publish outcome: {other:?}"),
                }
            }
            MiniAppCommand::ApproveBranch(bid) => {
                let out = match &self.signer {
                    Some(signer) => {
                        self.store
                            .approve_branch_with_signer(HUMAN_UI_USER, bid, None, signer.as_ref())
                            .await?
                    }
                    None => self.store.approve_branch(HUMAN_UI_USER, bid, None).await?,
                };
                if self.active_agent_branch == Some(bid) {
                    self.active_agent_branch = None;
                }
                match out {
                    DispatchOutcome::Approved {
                        revision,
                        dispatched_effect,
                        ..
                    } => format!(
                        "Approved branch {} -> Rev {} (effect={})",
                        bid.0,
                        revision.0,
                        dispatched_effect.is_some()
                    ),
                    other => format!("Approve outcome: {other:?}"),
                }
            }
            MiniAppCommand::RejectBranch(bid) => {
                self.store.reject_branch(HUMAN_UI_USER, bid).await?;
                if self.active_agent_branch == Some(bid) {
                    self.active_agent_branch = None;
                }
                format!("Rejected branch {} (zero-cost rollback)", bid.0)
            }
            MiniAppCommand::BlockedBySecureChrome { hit_node_id } => {
                format!(
                    "Blocked by Secure Chrome: approve or reject before interacting ({hit_node_id:?})"
                )
            }
            MiniAppCommand::IgnoredDisabled { node_id } => {
                format!("Ignored disabled control '{node_id}'")
            }
            MiniAppCommand::IgnoredShadowPreview { node_id } => {
                format!("Shadow preview overlay '{node_id}' is non-clickable")
            }
            MiniAppCommand::NoHit => "Clicked empty canvas area".to_string(),
        };

        self.session.last_status.clone_from(&status);
        Ok(status)
    }

    /// ウィンドウ上のポインタクリック座標 `(px, py)` をヒットテスト・ルーティングして実行する。
    pub async fn handle_pointer_click(
        &mut self,
        layout: &RetainedLayoutEngine,
        px: f32,
        py: f32,
    ) -> Result<(MiniAppCommand, String), StoreError> {
        let hit = layout.hit_test_interactive(px, py);
        self.handle_hit(hit.as_ref()).await
    }

    /// ヒットテストの結果（ノード ID はこのアプリのもの）をルーティングして実行する。
    pub async fn handle_hit(
        &mut self,
        hit: Option<&HitTestResult>,
    ) -> Result<(MiniAppCommand, String), StoreError> {
        let snap = self.read_view.snapshot();
        let cmd = route_pointer_click(hit, &snap, &mut self.session);
        let status = self.execute_command(cmd.clone()).await?;
        Ok((cmd, status))
    }

    /// 状態の変化を表す値（リビジョンと `ShadowBranch` の状態から作る）。変われば描き直す。
    pub fn fingerprint(&self) -> u64 {
        let snap = self.read_view.snapshot();
        let shadow = DirtyFrameTracker::compute_shadow_fingerprint(&snap);
        snap.revision.0.rotate_left(32) ^ shadow
    }

    /// 直前の操作の結果を記録する（操作の失敗を状態表示に出すため）。
    pub fn set_last_status(&mut self, status: String) {
        self.session.last_status = status;
    }

    /// `OsCoreStore` を安全にシャットダウンする。
    pub async fn shutdown(self) {
        self.store.shutdown().await;
    }
}

struct MiniAppWindowHost<'a> {
    rt: &'a tokio::runtime::Runtime,
    workspace: Option<MiniAppWorkspace>,
    window: Option<Arc<Window>>,
    instance: Option<wgpu::Instance>,
    surface: Option<wgpu::Surface<'static>>,
    surface_config: Option<wgpu::SurfaceConfiguration>,
    compositor: Option<GpuCompositor>,
    cursor_pos: (f32, f32),
    force_redraw: bool,
    last_title: String,
    startup_error: Option<CompositorError>,
    /// 表示中の起動画面。終わるまでミニアプリは描かず、入力も渡さない。
    splash: Option<BootSplash>,
}

impl ApplicationHandler for MiniAppWindowHost<'_> {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let initial_title = self.workspace.as_ref().map_or_else(
            || "Penumbra Compositor".to_string(),
            MiniAppWorkspace::window_title,
        );

        let attrs = Window::default_attributes()
            .with_title(initial_title.clone())
            .with_inner_size(LogicalSize::new(1024_u32, 680_u32));

        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                self.startup_error = Some(CompositorError::Window(e.to_string()));
                event_loop.exit();
                return;
            }
        };

        let size = window.inner_size();
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
        let surface = match instance.create_surface(Arc::clone(&window)) {
            Ok(s) => s,
            Err(e) => {
                self.startup_error = Some(CompositorError::SurfaceCreation(e.to_string()));
                event_loop.exit();
                return;
            }
        };

        match self.rt.block_on(GpuCompositor::new_for_surface(
            &instance,
            &surface,
            size.width.max(1),
            size.height.max(1),
        )) {
            Ok((compositor, config)) => {
                info!(
                    adapter = %compositor.adapter_info_summary(),
                    "Penumbra winit + wgpu surface compositor initialized"
                );
                window.request_redraw();
                self.window = Some(window);
                self.instance = Some(instance);
                self.surface = Some(surface);
                self.surface_config = Some(config);
                self.compositor = Some(compositor);
                self.last_title = initial_title;
                self.force_redraw = true;
                self.splash = Some(BootSplash::new(Instant::now(), BOOT_SPLASH_DURATION));
            }
            Err(e) => {
                self.startup_error = Some(e);
                event_loop.exit();
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => {
                event_loop.exit();
            }
            WindowEvent::Resized(new_size) => {
                if let (Some(compositor), Some(surface), Some(config), Some(window)) = (
                    self.compositor.as_ref(),
                    self.surface.as_ref(),
                    self.surface_config.as_mut(),
                    self.window.as_ref(),
                ) {
                    compositor.configure_surface(
                        surface,
                        config,
                        new_size.width.max(1),
                        new_size.height.max(1),
                    );
                    self.force_redraw = true;
                    window.request_redraw();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor_pos = (position.x as f32, position.y as f32);
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => {
                if self.skip_splash() {
                    return;
                }
                if let (Some(workspace), Some(compositor)) =
                    (self.workspace.as_mut(), self.compositor.as_ref())
                {
                    let (px, py) = self.cursor_pos;
                    match self.rt.block_on(workspace.handle_click(
                        compositor.layout_engine(),
                        px,
                        py,
                    )) {
                        Ok(outcome) => info!(?outcome, "mini-app pointer interaction"),
                        Err(e) => {
                            warn!(error = %e, "pointer command rejected");
                            workspace.report_error(&e);
                        }
                    }
                    self.refresh_title_and_redraw();
                }
            }
            WindowEvent::KeyboardInput {
                event:
                    KeyEvent {
                        state: ElementState::Pressed,
                        physical_key: PhysicalKey::Code(code),
                        ..
                    },
                ..
            } => {
                if self.skip_splash() {
                    return;
                }
                let Some(key) = shell_key_from_winit(code) else {
                    return;
                };
                if let Some(workspace) = self.workspace.as_mut() {
                    match self.rt.block_on(workspace.handle_key(key)) {
                        Ok(WorkspaceOutcome::Quit) => {
                            event_loop.exit();
                            return;
                        }
                        Ok(WorkspaceOutcome::Nothing) => return,
                        Ok(outcome) => info!(?outcome, "mini-app keyboard action"),
                        Err(e) => {
                            warn!(error = %e, "keyboard action failed");
                            workspace.report_error(&e);
                        }
                    }
                    self.refresh_title_and_redraw();
                }
            }
            WindowEvent::RedrawRequested => {
                if let (
                    Some(compositor),
                    Some(surface),
                    Some(config),
                    Some(workspace),
                    Some(window),
                ) = (
                    self.compositor.as_mut(),
                    self.surface.as_ref(),
                    self.surface_config.as_mut(),
                    self.workspace.as_ref(),
                    self.window.as_ref(),
                ) {
                    let size = window.inner_size();
                    if size.width == 0 || size.height == 0 {
                        return;
                    }
                    let now = Instant::now();
                    if self.splash.is_some_and(|s| s.is_done(now)) {
                        // 起動画面を閉じ、ミニアプリを描き直す
                        self.splash = None;
                        self.force_redraw = true;
                    }
                    compositor.set_status_line(Some(workspace.status_line()));
                    let presented = match self.splash {
                        Some(splash) => {
                            boot_screen_frame(size.width, size.height, splash.progress(now))
                                .map_err(CompositorError::from)
                                .and_then(|frame| compositor.present_scene(surface, &frame))
                                .map(|_| ())
                        }
                        None => compositor
                            .present_workspace(
                                surface,
                                &workspace.app_frames(),
                                workspace.fingerprint(),
                                size.width,
                                size.height,
                                self.force_redraw,
                            )
                            .map(|_| self.force_redraw = false),
                    };
                    match presented {
                        Ok(()) => {}
                        Err(CompositorError::SurfaceAcquire(msg))
                            if msg.to_ascii_lowercase().contains("lost")
                                || msg.to_ascii_lowercase().contains("outdated")
                                || msg.to_ascii_lowercase().contains("changed") =>
                        {
                            compositor.configure_surface(surface, config, size.width, size.height);
                            self.force_redraw = true;
                            window.request_redraw();
                        }
                        Err(e) => {
                            error!(error = %e, "surface render failed");
                        }
                    }

                    let next_title = workspace.window_title();
                    if next_title != self.last_title {
                        window.set_title(&next_title);
                        self.last_title = next_title;
                    }
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        event_loop.set_control_flow(ControlFlow::WaitUntil(
            Instant::now() + Duration::from_micros(8_333),
        ));

        if let (Some(compositor), Some(workspace), Some(window)) = (
            self.compositor.as_ref(),
            self.workspace.as_ref(),
            self.window.as_ref(),
        ) {
            let size = window.inner_size();
            if self.splash.is_some()
                || self.force_redraw
                || compositor.workspace_needs_render(
                    workspace.fingerprint(),
                    size.width,
                    size.height,
                )
            {
                window.request_redraw();
            }
        }
    }
}

impl MiniAppWindowHost<'_> {
    /// 起動画面の表示中なら打ち切って `true` を返す（その入力はミニアプリへ渡さない）。
    fn skip_splash(&mut self) -> bool {
        let Some(splash) = self.splash.as_mut() else {
            return false;
        };
        splash.skip();
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
        true
    }

    fn refresh_title_and_redraw(&mut self) {
        if let (Some(workspace), Some(window)) = (self.workspace.as_ref(), self.window.as_ref()) {
            let next_title = workspace.window_title();
            if next_title != self.last_title {
                window.set_title(&next_title);
                self.last_title = next_title;
            }
            self.force_redraw = true;
            window.request_redraw();
        }
    }
}

/// `winit` のキーを KMS モードと共通の `ShellKey` に変換する。
fn shell_key_from_winit(code: KeyCode) -> Option<ShellKey> {
    match code {
        KeyCode::KeyQ => Some(ShellKey::Quit),
        KeyCode::KeyA => Some(ShellKey::AiDraft),
        KeyCode::KeyP => Some(ShellKey::AiPublish),
        KeyCode::KeyY | KeyCode::Enter | KeyCode::NumpadEnter => Some(ShellKey::Approve),
        KeyCode::KeyN | KeyCode::Escape => Some(ShellKey::Reject),
        _ => None,
    }
}

/// ライブ `winit` ウィンドウ + 3 レイヤー `wgpu` コンポジタによる対話型ミニアプリを起動する。
/// メインスレッド（Tokio `Runtime` 外）から呼び出すこと。
pub fn run_mini_app_window(
    rt: &tokio::runtime::Runtime,
    signer: Option<Arc<dyn ApprovalSigner>>,
) -> Result<(), CompositorError> {
    let event_loop = EventLoop::new().map_err(|e| CompositorError::Window(e.to_string()))?;
    let (workspace, store_handles) = {
        let _guard = rt.enter();
        MiniAppWorkspace::spawn_demo(signer)
    };

    let mut host = MiniAppWindowHost {
        rt,
        workspace: Some(workspace),
        window: None,
        instance: None,
        surface: None,
        surface_config: None,
        compositor: None,
        cursor_pos: (0.0, 0.0),
        force_redraw: true,
        last_title: String::new(),
        startup_error: None,
        splash: None,
    };

    let run_res = event_loop
        .run_app(&mut host)
        .map_err(|e| CompositorError::Window(e.to_string()));

    if let Some(workspace) = host.workspace.take() {
        rt.block_on(async move {
            workspace.shutdown().await;
            for handle in store_handles {
                let _ = handle.await;
            }
        });
    }

    if let Some(err) = host.startup_error {
        return Err(err);
    }
    run_res
}
