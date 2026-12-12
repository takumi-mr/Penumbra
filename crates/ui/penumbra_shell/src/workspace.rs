//! 複数のアプリを 1 枚の画面に並べて動かす（ADR-0095）。起動・終了もここで行う（ADR-0106）。
//!
//! アプリごとに別の `OsCoreStore` と `CapabilityAuthority` を持ち、状態も権限も共有しない。
//! 画面は `penumbra_scene::workspace` がアプリごとのカードとしてまとめる。入力は次のように振り分ける。
//!
//! - **承認待ちのアプリがあるとき**: 承認枠（`Secure Chrome`）だけが入力を受ける。クリックも
//!   `Y` / `N` も、承認枠の対象のアプリ（並び順で最初の承認待ち）へ送る。
//! - **それ以外**: クリックは、押された位置のカードのアプリへ送り、そのアプリを選択中にする。
//!   キー操作（`A` / `P`）は選択中のアプリへ送る。
//!
//! アプリの起動・終了・再起動は、カーネルが作ったボタンを人間がクリックしたときだけ行う。
//! 起動できるのは [`APP_CATALOG`] のアプリだけで、エージェント向けの経路はない。
//! ストアのタスクが終了要求なしに終わったアプリは「停止」とし、承認の対象にせず、入力も渡さない。

use crate::input::{KeyOutcome, ShellKey, key_command};
use crate::{MiniAppCommand, MiniAppRuntime};
use penumbra_capability::attestation::ApprovalSigner;
use penumbra_core::core_types::ViewNodeIr;
use penumbra_core::runtime_model::StoreError;
use penumbra_scene::layout_engine::{HitTestResult, RetainedLayoutEngine};
use penumbra_scene::workspace::{
    AppFrame, LauncherEntry, ShellCommand, WorkspaceFrame, shell_command, split_node_id,
};
use std::sync::Arc;
use tokio::task::JoinHandle;
use tracing::warn;

/// 起動できるアプリ（ID と見出し）。見出しは承認枠にも出るので、アプリ自身ではなくシェルが決める。
pub const APP_CATALOG: [(&str, &str); 3] = [
    ("alpha", "Workspace Alpha"),
    ("beta", "Workspace Beta"),
    ("gamma", "Workspace Gamma"),
];

/// 起動直後に動かすアプリの数（[`APP_CATALOG`] の先頭から）。
const BOOT_APPS: usize = 2;

/// 動いている（または停止した）1 つのアプリ。
#[derive(Debug)]
pub struct WorkspaceApp {
    pub app_id: String,
    pub title: String,
    pub runtime: MiniAppRuntime,
    /// ストアのイベントループ。終了要求の前に終われば異常終了。
    store_task: JoinHandle<()>,
}

impl WorkspaceApp {
    fn spawn(app_id: &str, title: &str, signer: Option<Arc<dyn ApprovalSigner>>) -> Self {
        let (runtime, store_task) = MiniAppRuntime::spawn_demo(signer);
        Self {
            app_id: app_id.to_string(),
            title: title.to_string(),
            runtime,
            store_task,
        }
    }

    /// 異常終了したか。
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.store_task.is_finished()
    }

    fn awaiting_approval(&self) -> bool {
        !self.is_stopped() && self.runtime.read_view().snapshot().has_pending_approval()
    }

    async fn shutdown(self) {
        self.runtime.shutdown().await;
        if let Err(error) = self.store_task.await {
            warn!(app_id = %self.app_id, %error, "app store task ended abnormally");
        }
    }
}

/// 入力を処理した結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceOutcome {
    /// アプリへ送って実行した。
    Handled {
        app_id: String,
        command: MiniAppCommand,
        status: String,
    },
    /// 選択中のアプリを変えただけ。
    Focused { app_id: String },
    /// アプリを起動した。
    Launched { app_id: String },
    /// アプリを終了した。
    Closed { app_id: String },
    /// 停止したアプリを起動し直した。
    Restarted { app_id: String },
    /// 終了の要求（`Q`）。
    Quit,
    /// 何もしなかった。
    Nothing,
}

/// 動いているアプリと、入力の対象として選ばれているアプリ。
#[derive(Debug)]
pub struct MiniAppWorkspace {
    apps: Vec<WorkspaceApp>,
    focused: usize,
    /// 起動するアプリのストアに登録する署名デバイス。
    signer: Option<Arc<dyn ApprovalSigner>>,
    /// 起動・終了のたびに増える値（描き直しの判定に使う）。
    generation: u64,
}

impl MiniAppWorkspace {
    /// カタログの先頭のアプリを、それぞれ別のストアで起動する。Tokio ランタイムの中で呼ぶこと。
    #[must_use]
    pub fn spawn_demo(signer: Option<Arc<dyn ApprovalSigner>>) -> Self {
        let apps = APP_CATALOG
            .into_iter()
            .take(BOOT_APPS)
            // 同じ署名デバイスを各アプリのストアに登録する
            .map(|(app_id, title)| WorkspaceApp::spawn(app_id, title, signer.clone()))
            .collect();
        Self {
            apps,
            focused: 0,
            signer,
            generation: 0,
        }
    }

    pub fn apps(&self) -> &[WorkspaceApp] {
        &self.apps
    }

    /// 選択中のアプリ。動いているアプリがなければ `None`。
    pub fn focused(&self) -> Option<&WorkspaceApp> {
        self.apps.get(self.focused)
    }

    /// 承認枠の対象のアプリ（並び順で最初の承認待ち）の位置。
    fn approval_owner(&self) -> Option<usize> {
        self.apps.iter().position(WorkspaceApp::awaiting_approval)
    }

    /// コンポジタへ渡す、アプリごとの画面とランチャーの内容。
    pub fn frame(&self) -> WorkspaceFrame {
        let apps = self
            .apps
            .iter()
            .enumerate()
            .map(|(i, app)| {
                let view = app.runtime.read_view();
                let snap = view.snapshot();
                let stopped = app.is_stopped();
                AppFrame {
                    app_id: app.app_id.clone(),
                    title: app.title.clone(),
                    view: if stopped {
                        empty_view()
                    } else {
                        view.project_view()
                    },
                    awaiting_approval: !stopped && snap.has_pending_approval(),
                    diff_count: if stopped {
                        0
                    } else {
                        snap.primary_shadow().map_or(0, |b| b.diff.entries.len())
                    },
                    focused: i == self.focused,
                    stopped,
                }
            })
            .collect();
        let launcher = APP_CATALOG
            .into_iter()
            .map(|(app_id, title)| LauncherEntry {
                app_id: app_id.to_string(),
                title: title.to_string(),
                running: self.index_of(app_id).is_some(),
            })
            .collect();
        WorkspaceFrame { apps, launcher }
    }

    /// 画面全体の状態の変化を表す値。どのアプリの状態・選択・起動や停止が変わっても値が変わる。
    pub fn fingerprint(&self) -> u64 {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        let mut mix = |v: u64| {
            hash ^= v;
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        };
        mix(self.generation);
        mix(self.focused as u64);
        for app in &self.apps {
            mix(app.runtime.fingerprint());
            mix(u64::from(app.is_stopped()));
        }
        hash
    }

    /// 画面の下端に出す 1 行（選択中のアプリの状態）。
    pub fn status_line(&self) -> String {
        match self.focused() {
            None => "No apps running. Launch one from the bar above.".to_string(),
            Some(app) if app.is_stopped() => {
                format!("[{}] stopped unexpectedly. Restart or close it.", app.title)
            }
            Some(app) => format!("[{}] {}", app.title, app.runtime.status_line()),
        }
    }

    /// ウィンドウタイトル（選択中のアプリの状態）。
    pub fn window_title(&self) -> String {
        match self.focused() {
            None => "Penumbra - no apps".to_string(),
            Some(app) if app.is_stopped() => format!("{} - stopped", app.title),
            Some(app) => format!("{} - {}", app.title, app.runtime.window_title()),
        }
    }

    /// 画面座標のクリックを、承認枠・起動や終了のボタン・押されたカードのアプリの順に振り分ける。
    ///
    /// # Errors
    /// 送り先のアプリのストアが操作を拒んだ場合。
    pub async fn handle_click(
        &mut self,
        layout: &RetainedLayoutEngine,
        x: f32,
        y: f32,
    ) -> Result<WorkspaceOutcome, StoreError> {
        let hit = layout.hit_test_interactive(x, y);
        // 承認待ちの間は承認枠だけが入力を受ける（その他の位置は遮断として扱う）
        if let Some(owner) = self.approval_owner() {
            return self.dispatch_hit(owner, hit.as_ref()).await;
        }
        if let Some(command) = hit.as_ref().and_then(|h| shell_command(&h.node_id)) {
            return Ok(self.run_shell_command(command).await);
        }
        let Some(target) = layout
            .hit_test(x, y)
            .and_then(|h| split_node_id(&h.node_id))
            .and_then(|(app_id, _)| self.index_of(&app_id))
        else {
            return Ok(WorkspaceOutcome::Nothing);
        };
        self.focused = target;
        // 描画の後で停止したアプリには、古い画面のボタンがあっても渡さない
        if self.apps[target].is_stopped() {
            return Ok(WorkspaceOutcome::Focused {
                app_id: self.apps[target].app_id.clone(),
            });
        }
        match hit {
            Some(mut hit) => {
                // 当たったボタンが押された位置のカードのものであることを確かめ、元の ID に戻す
                let Some((app_id, original)) = split_node_id(&hit.node_id) else {
                    return Ok(WorkspaceOutcome::Focused {
                        app_id: self.apps[target].app_id.clone(),
                    });
                };
                if self.index_of(&app_id) != Some(target) {
                    return Ok(WorkspaceOutcome::Nothing);
                }
                hit.node_id = original;
                self.dispatch_hit(target, Some(&hit)).await
            }
            None => Ok(WorkspaceOutcome::Focused {
                app_id: self.apps[target].app_id.clone(),
            }),
        }
    }

    /// キー操作を送る。承認待ちの間は承認枠の対象のアプリへ、それ以外は選択中のアプリへ。
    ///
    /// # Errors
    /// 送り先のアプリのストアが操作を拒んだ場合。
    pub async fn handle_key(&mut self, key: ShellKey) -> Result<WorkspaceOutcome, StoreError> {
        let owner = self.approval_owner();
        let target = owner.unwrap_or(self.focused);
        let Some(app) = self.apps.get_mut(target).filter(|a| !a.is_stopped()) else {
            return Ok(match key {
                ShellKey::Quit => WorkspaceOutcome::Quit,
                _ => WorkspaceOutcome::Nothing,
            });
        };
        // 承認待ちの間は、承認・却下・終了以外のキーを受け付けない
        if owner.is_some() && !matches!(key, ShellKey::Approve | ShellKey::Reject | ShellKey::Quit)
        {
            let command = MiniAppCommand::BlockedBySecureChrome { hit_node_id: None };
            let status = app.runtime.execute_command(command.clone()).await?;
            return Ok(WorkspaceOutcome::Handled {
                app_id: app.app_id.clone(),
                command,
                status,
            });
        }
        match key_command(key, &app.runtime.read_view().snapshot()) {
            KeyOutcome::Quit => Ok(WorkspaceOutcome::Quit),
            KeyOutcome::Nothing => Ok(WorkspaceOutcome::Nothing),
            KeyOutcome::Command(command) => {
                let status = app.runtime.execute_command(command.clone()).await?;
                Ok(WorkspaceOutcome::Handled {
                    app_id: app.app_id.clone(),
                    command,
                    status,
                })
            }
        }
    }

    /// 操作の失敗を、選択中のアプリの状態表示に出す。
    pub fn report_error(&mut self, error: &StoreError) {
        let i = self.approval_owner().unwrap_or(self.focused);
        if let Some(app) = self.apps.get_mut(i) {
            app.runtime.set_last_status(format!("Error: {error}"));
        }
    }

    /// すべてのアプリのストアを止め、終了を待つ。
    pub async fn shutdown(self) {
        for app in self.apps {
            app.shutdown().await;
        }
    }

    fn index_of(&self, app_id: &str) -> Option<usize> {
        self.apps.iter().position(|a| a.app_id == app_id)
    }

    /// 起動・終了・再起動を行う。今の状態に合わない操作（古い画面のボタン）は何もしない。
    async fn run_shell_command(&mut self, command: ShellCommand) -> WorkspaceOutcome {
        let outcome = match command {
            ShellCommand::Launch(app_id) => {
                let entry = APP_CATALOG.into_iter().find(|(id, _)| *id == app_id);
                let (Some((id, title)), None) = (entry, self.index_of(&app_id)) else {
                    return WorkspaceOutcome::Nothing;
                };
                self.apps
                    .push(WorkspaceApp::spawn(id, title, self.signer.clone()));
                self.focused = self.apps.len() - 1;
                WorkspaceOutcome::Launched { app_id }
            }
            ShellCommand::Close(app_id) => {
                let Some(index) = self.index_of(&app_id) else {
                    return WorkspaceOutcome::Nothing;
                };
                let app = self.apps.remove(index);
                // 別のアプリを閉じても、選択中のアプリは変えない
                if index < self.focused {
                    self.focused -= 1;
                }
                self.focused = self.focused.min(self.apps.len().saturating_sub(1));
                app.shutdown().await;
                WorkspaceOutcome::Closed { app_id }
            }
            ShellCommand::Restart(app_id) => {
                let Some(index) = self
                    .index_of(&app_id)
                    .filter(|&i| self.apps[i].is_stopped())
                else {
                    return WorkspaceOutcome::Nothing;
                };
                let title = self.apps[index].title.clone();
                let fresh = WorkspaceApp::spawn(&app_id, &title, self.signer.clone());
                std::mem::replace(&mut self.apps[index], fresh)
                    .shutdown()
                    .await;
                self.focused = index;
                WorkspaceOutcome::Restarted { app_id }
            }
        };
        self.generation += 1;
        outcome
    }

    async fn dispatch_hit(
        &mut self,
        index: usize,
        hit: Option<&HitTestResult>,
    ) -> Result<WorkspaceOutcome, StoreError> {
        let app = &mut self.apps[index];
        let (command, status) = app.runtime.handle_hit(hit).await?;
        Ok(WorkspaceOutcome::Handled {
            app_id: app.app_id.clone(),
            command,
            status,
        })
    }
}

/// 停止したアプリの画面の代わりに渡す、中身のない木。
fn empty_view() -> ViewNodeIr {
    ViewNodeIr {
        id: "root".to_string(),
        kind: "RootWindow".to_string(),
        label: String::new(),
        enabled: false,
        layer_tag: 0,
        diff_badge: None,
        children: Vec::new(),
    }
}
