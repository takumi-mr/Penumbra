//! 物理入力からシェル操作への対応付け（ADR-0042）。デバイスに依存しない純粋ロジック。
//!
//! winit（ウィンドウモード）と HAL の物理入力（KMS モード）の両方が、キー操作を
//! `ShellKey` に変換してから `key_command` で同じミニアプリコマンドへ対応付ける。
//! KMS モードでは HAL の物理デバイス由来のイベントだけがここに届き、
//! 結果の操作は `MiniAppRuntime` を通じて `Origin::Human` として適用される。

use crate::MiniAppCommand;
use penumbra_core::runtime_model::{BranchStatus, Snapshot};
use penumbra_demo::WorkspaceDomain;
use penumbra_hal::input::{InputEvent, KeyCode, PointerButton};

/// シェルが扱うキー操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellKey {
    /// 終了（Q）。
    Quit,
    /// AI に下書きさせる（A）。
    AiDraft,
    /// AI に公開を要求させる（P）。
    AiPublish,
    /// 承認待ちのブランチを承認（Y / Enter）。
    Approve,
    /// 承認待ちのブランチを却下（N / Esc）。
    Reject,
}

impl ShellKey {
    /// evdev キーコード（HAL の物理キーボード）から変換する。
    #[must_use]
    pub fn from_evdev(key: KeyCode) -> Option<Self> {
        match key {
            KeyCode::Q => Some(Self::Quit),
            KeyCode::A => Some(Self::AiDraft),
            KeyCode::P => Some(Self::AiPublish),
            KeyCode::Y | KeyCode::ENTER | KeyCode::KP_ENTER => Some(Self::Approve),
            KeyCode::N | KeyCode::ESC => Some(Self::Reject),
            _ => None,
        }
    }
}

/// キー操作の結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyOutcome {
    Quit,
    Command(MiniAppCommand),
    /// 対象がない（承認待ちのブランチがないなど）。
    Nothing,
}

/// キー操作をミニアプリのコマンドへ対応付ける。承認・却下は最初の承認待ちブランチが対象。
#[must_use]
pub fn key_command(key: ShellKey, snapshot: &Snapshot<WorkspaceDomain>) -> KeyOutcome {
    let awaiting = || {
        snapshot
            .shadow_branches
            .values()
            .find(|b| b.status == BranchStatus::AwaitingApproval)
            .map(|b| b.branch_id)
    };
    match key {
        ShellKey::Quit => KeyOutcome::Quit,
        ShellKey::AiDraft => KeyOutcome::Command(MiniAppCommand::TriggerAiDraft),
        ShellKey::AiPublish => KeyOutcome::Command(MiniAppCommand::TriggerAiPublish),
        ShellKey::Approve => awaiting().map_or(KeyOutcome::Nothing, |id| {
            KeyOutcome::Command(MiniAppCommand::ApproveBranch(id))
        }),
        ShellKey::Reject => awaiting().map_or(KeyOutcome::Nothing, |id| {
            KeyOutcome::Command(MiniAppCommand::RejectBranch(id))
        }),
    }
}

/// 物理入力を振り分けた結果。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RoutedInput {
    /// 左ボタンが押された（画面座標）。
    Click {
        x: f32,
        y: f32,
    },
    /// キーが押された。
    Key(ShellKey),
    /// ポインタが動いた（カーソルの再描画が必要）。
    CursorMoved {
        x: f32,
        y: f32,
    },
    Ignored,
}

/// 物理ポインタの位置を画面内で追跡し、入力イベントを振り分ける。
#[derive(Debug, Clone)]
pub struct PhysicalInputRouter {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

impl PhysicalInputRouter {
    /// 画面サイズを受け取り、カーソルを中央に置く。
    #[must_use]
    pub fn new(width: u32, height: u32) -> Self {
        // KMS のモード解像度は u16 に収まる
        let dim = |v: u32| f32::from(u16::try_from(v.max(1)).unwrap_or(u16::MAX));
        let (width, height) = (dim(width), dim(height));
        Self {
            x: width / 2.0,
            y: height / 2.0,
            width,
            height,
        }
    }

    #[must_use]
    pub fn position(&self) -> (f32, f32) {
        (self.x, self.y)
    }

    fn move_to(&mut self, x: f64, y: f64) -> RoutedInput {
        self.x = (x as f32).clamp(0.0, self.width - 1.0);
        self.y = (y as f32).clamp(0.0, self.height - 1.0);
        RoutedInput::CursorMoved {
            x: self.x,
            y: self.y,
        }
    }

    /// 入力イベントを 1 つ処理する。キーとボタンは押下時のみ反応する。
    pub fn route(&mut self, event: &InputEvent) -> RoutedInput {
        match *event {
            InputEvent::PointerMotion { dx, dy } => {
                self.move_to(f64::from(self.x) + dx, f64::from(self.y) + dy)
            }
            InputEvent::PointerMotionAbsolute { x, y } => self.move_to(
                x.clamp(0.0, 1.0) * f64::from(self.width),
                y.clamp(0.0, 1.0) * f64::from(self.height),
            ),
            InputEvent::PointerButton {
                button: PointerButton::Left,
                pressed: true,
            } => RoutedInput::Click {
                x: self.x,
                y: self.y,
            },
            InputEvent::Key { key, pressed: true } => {
                ShellKey::from_evdev(key).map_or(RoutedInput::Ignored, RoutedInput::Key)
            }
            _ => RoutedInput::Ignored,
        }
    }
}
