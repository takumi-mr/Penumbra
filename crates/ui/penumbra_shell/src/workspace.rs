//! 複数のアプリを 1 枚の画面に並べて動かす（ADR-0095）。
//!
//! アプリごとに別の `OsCoreStore` と `CapabilityAuthority` を持ち、状態も権限も共有しない。
//! 画面は `penumbra_scene::workspace` がアプリごとのカードとしてまとめる。入力は次のように振り分ける。
//!
//! - **承認待ちのアプリがあるとき**: 承認枠（`Secure Chrome`）だけが入力を受ける。クリックも
//!   `Y` / `N` も、承認枠の対象のアプリ（並び順で最初の承認待ち）へ送る。
//! - **それ以外**: クリックは、押された位置のカードのアプリへ送り、そのアプリを選択中にする。
//!   キー操作（`A` / `P`）は選択中のアプリへ送る。

use crate::input::{KeyOutcome, ShellKey, key_command};
use crate::{MiniAppCommand, MiniAppRuntime};
use penumbra_capability::attestation::ApprovalSigner;
use penumbra_core::runtime_model::StoreError;
use penumbra_scene::layout_engine::{HitTestResult, RetainedLayoutEngine};
use penumbra_scene::workspace::{AppFrame, split_node_id};
use std::sync::Arc;
use tokio::task::JoinHandle;

/// 画面に並べる 1 つのアプリ。
#[derive(Debug)]
pub struct WorkspaceApp {
    pub app_id: String,
    pub title: String,
    pub runtime: MiniAppRuntime,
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
    /// 終了の要求（`Q`）。
    Quit,
    /// 何もしなかった。
    Nothing,
}

/// 複数のアプリと、入力の対象として選ばれているアプリ。
#[derive(Debug)]
pub struct MiniAppWorkspace {
    apps: Vec<WorkspaceApp>,
    focused: usize,
}

/// デモで並べるアプリ（ID と見出し）。
pub const DEMO_APPS: [(&str, &str); 2] = [("alpha", "Workspace Alpha"), ("beta", "Workspace Beta")];

impl MiniAppWorkspace {
    /// アプリを並べる。最初のアプリを選択中にする。
    ///
    /// # Panics
    /// `apps` が空の場合。
    #[must_use]
    pub fn new(apps: Vec<WorkspaceApp>) -> Self {
        assert!(!apps.is_empty(), "a workspace needs at least one app");
        Self { apps, focused: 0 }
    }

    /// デモのアプリ（[`DEMO_APPS`]）を、それぞれ別のストアで起動する。Tokio ランタイムの中で呼ぶこと。
    pub fn spawn_demo(mut signer: Option<Arc<dyn ApprovalSigner>>) -> (Self, Vec<JoinHandle<()>>) {
        let mut apps = Vec::new();
        let mut handles = Vec::new();
        for (i, (app_id, title)) in DEMO_APPS.into_iter().enumerate() {
            // 同じ署名デバイスを各アプリのストアに登録する
            let signer = if i + 1 == DEMO_APPS.len() {
                signer.take()
            } else {
                signer.clone()
            };
            let (runtime, handle) = MiniAppRuntime::spawn_demo(signer);
            apps.push(WorkspaceApp {
                app_id: app_id.to_string(),
                title: title.to_string(),
                runtime,
            });
            handles.push(handle);
        }
        (Self::new(apps), handles)
    }

    pub fn apps(&self) -> &[WorkspaceApp] {
        &self.apps
    }

    /// 選択中のアプリ。
    pub fn focused(&self) -> &WorkspaceApp {
        &self.apps[self.focused]
    }

    /// 承認枠の対象のアプリ（並び順で最初の承認待ち）の位置。
    fn approval_owner(&self) -> Option<usize> {
        self.apps
            .iter()
            .position(|a| a.runtime.read_view().snapshot().has_pending_approval())
    }

    /// コンポジタへ渡す、アプリごとの画面。
    pub fn app_frames(&self) -> Vec<AppFrame> {
        self.apps
            .iter()
            .enumerate()
            .map(|(i, app)| {
                let view = app.runtime.read_view();
                let snap = view.snapshot();
                AppFrame {
                    app_id: app.app_id.clone(),
                    title: app.title.clone(),
                    view: view.project_view(),
                    awaiting_approval: snap.has_pending_approval(),
                    diff_count: snap.primary_shadow().map_or(0, |b| b.diff.entries.len()),
                    focused: i == self.focused,
                }
            })
            .collect()
    }

    /// 画面全体の状態の変化を表す値。どのアプリの状態か選択が変わっても値が変わる。
    pub fn fingerprint(&self) -> u64 {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        let mut mix = |v: u64| {
            hash ^= v;
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        };
        mix(self.focused as u64);
        for app in &self.apps {
            mix(app.runtime.fingerprint());
        }
        hash
    }

    /// 画面の下端に出す 1 行（選択中のアプリの状態）。
    pub fn status_line(&self) -> String {
        let app = self.focused();
        format!("[{}] {}", app.title, app.runtime.status_line())
    }

    /// ウィンドウタイトル（選択中のアプリの状態）。
    pub fn window_title(&self) -> String {
        let app = self.focused();
        format!("{} - {}", app.title, app.runtime.window_title())
    }

    /// 画面座標のクリックを、承認枠か押されたカードのアプリへ送る。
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
        let Some(target) = layout
            .hit_test(x, y)
            .and_then(|h| split_node_id(&h.node_id))
            .and_then(|(app_id, _)| self.index_of(&app_id))
        else {
            return Ok(WorkspaceOutcome::Nothing);
        };
        self.focused = target;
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
        let app = &mut self.apps[target];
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
        self.apps[i]
            .runtime
            .set_last_status(format!("Error: {error}"));
    }

    /// すべてのアプリのストアを止める。
    pub async fn shutdown(self) {
        for app in self.apps {
            app.runtime.shutdown().await;
        }
    }

    fn index_of(&self, app_id: &str) -> Option<usize> {
        self.apps.iter().position(|a| a.app_id == app_id)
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
