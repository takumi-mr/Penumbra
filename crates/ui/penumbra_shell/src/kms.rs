//! DRM/KMS 全画面モード（ADR-0042）。
//!
//! X11 / Wayland を使わず、コンポジタの出力を KMS で直接スキャンアウトし、
//! libinput の物理入力だけを `Origin::Human` の操作として受け付ける。

use crate::MiniAppRuntime;
use crate::cursor::draw_cursor;
use crate::input::{KeyOutcome, PhysicalInputRouter, RoutedInput, key_command};
use penumbra_capability::attestation::ApprovalSigner;
use penumbra_compositor::gpu_compositor::{CompositorError, GpuCompositor};
use penumbra_core::runtime_model::StoreError;
use penumbra_hal::display::KmsDisplay;
use penumbra_hal::input::{InputEvent, InputSource, LibinputSource};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

/// 入力待ちの最大時間。AI の非同期な状態変化もこの間隔で描画に反映される。
const FRAME_INTERVAL: Duration = Duration::from_millis(16);

/// KMS モードの起動オプション。
#[derive(Debug, Clone)]
pub struct KmsOptions {
    /// 出力先の DRM デバイス。`None` なら `/dev/dri/card*` から自動で選ぶ。
    pub card: Option<PathBuf>,
    /// libinput に割り当てる udev seat（通常 `seat0`）。
    pub seat: String,
}

impl Default for KmsOptions {
    fn default() -> Self {
        Self {
            card: None,
            seat: "seat0".to_string(),
        }
    }
}

/// KMS モードの失敗。
#[derive(Debug, thiserror::Error)]
pub enum KmsError {
    #[error("display: {0}")]
    Display(std::io::Error),
    #[error("input: {0}")]
    Input(std::io::Error),
    #[error("compositor: {0}")]
    Compositor(#[from] CompositorError),
    #[error("store: {0}")]
    Store(#[from] StoreError),
}

/// 封鎖の前に開いておく KMS モードのデバイス（ADR-0043）。
///
/// DRM カードと libinput（udev のホットプラグ監視ソケットを含む）はスレッドを作らずに開けるので、
/// `penumbrad` はこれを開いてからシステムコール封鎖をかけ、GPU ドライバの読み込みは封鎖後に行う。
pub struct KmsDevices {
    screen: KmsDisplay,
    input: LibinputSource,
}

impl std::fmt::Debug for KmsDevices {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KmsDevices")
            .field("screen", &self.screen)
            .field("input", &self.input)
            .finish()
    }
}

impl KmsDevices {
    /// 出力先の DRM デバイスと物理入力を開く。スレッドは作らない。
    ///
    /// # Errors
    /// ディスプレイまたは入力デバイスを開けない場合。
    pub fn open(options: &KmsOptions) -> Result<Self, KmsError> {
        let screen = match &options.card {
            Some(card) => KmsDisplay::open(card),
            None => KmsDisplay::open_first(),
        }
        .map_err(KmsError::Display)?;
        let input = LibinputSource::open_seat(&options.seat).map_err(KmsError::Input)?;
        Ok(Self { screen, input })
    }

    /// 例: `HDMI-A-1 1920x1080@60 on /dev/dri/card0`。
    #[must_use]
    pub fn mode_summary(&self) -> String {
        self.screen.mode_summary()
    }
}

/// 開いておいたデバイスでミニアプリを全画面実行する。Q キーで終了する。
/// メインスレッド（Tokio `Runtime` 外）から呼び出すこと。
///
/// # Errors
/// GPU の初期化や描画、ディスプレイ・入力デバイスの操作に失敗した場合。
pub fn run_mini_app_kms(
    rt: &tokio::runtime::Runtime,
    signer: Option<Arc<dyn ApprovalSigner>>,
    devices: KmsDevices,
) -> Result<(), KmsError> {
    let KmsDevices {
        mut screen,
        mut input,
    } = devices;
    let compositor = rt.block_on(GpuCompositor::new_headless())?;
    info!(
        display = %screen.mode_summary(),
        adapter = %compositor.adapter_info_summary(),
        "KMS mode started: Q quits, A drafts, P publishes, Y approves, N rejects"
    );

    let (runtime, store_handle) = {
        let _guard = rt.enter();
        MiniAppRuntime::spawn_demo(signer)
    };
    let (runtime, loop_result) = event_loop(rt, &mut screen, &mut input, compositor, runtime);
    // 描画ループの結果にかかわらずストアを止める
    rt.block_on(async move {
        runtime.shutdown().await;
        let _ = store_handle.await;
    });
    loop_result
}

fn event_loop(
    rt: &tokio::runtime::Runtime,
    screen: &mut KmsDisplay,
    input: &mut LibinputSource,
    mut compositor: GpuCompositor,
    mut runtime: MiniAppRuntime,
) -> (MiniAppRuntime, Result<(), KmsError>) {
    let (width, height) = screen.size();
    let view = runtime.read_view();
    let mut router = PhysicalInputRouter::new(width, height);
    let mut base_frame: Option<Vec<u8>> = None;
    let mut scratch: Vec<u8> = Vec::new();
    let mut needs_present = true;
    let mut last_status = String::new();

    loop {
        // 1. 状態が変わっていれば GPU で再描画（変化がなければ None）
        match rt.block_on(compositor.render_from_read_view(
            &view,
            width,
            height,
            base_frame.is_none(),
        )) {
            Ok(Some(frame)) => {
                base_frame = Some(frame.rgba_pixels);
                needs_present = true;
            }
            Ok(None) => {}
            Err(e) => return (runtime, Err(e.into())),
        }

        // 2. カーソルを重ねて表示（垂直同期で待つ）
        if needs_present {
            if let Some(base) = &base_frame {
                scratch.clear();
                scratch.extend_from_slice(base);
                draw_cursor(&mut scratch, (width, height), router.position());
                if let Err(e) = screen.present(&scratch, (width, height)) {
                    return (runtime, Err(KmsError::Display(e)));
                }
            }
            needs_present = false;
        }

        // 3. 物理入力を処理
        let events = match input.poll_events(Some(FRAME_INTERVAL)) {
            Ok(events) => events,
            Err(e) => return (runtime, Err(KmsError::Input(e))),
        };
        for event in &events {
            match event {
                InputEvent::DeviceAdded { name } => info!(%name, "input device added"),
                InputEvent::DeviceRemoved { name } => info!(%name, "input device removed"),
                _ => {}
            }
            match router.route(event) {
                RoutedInput::CursorMoved { .. } => needs_present = true,
                RoutedInput::Click { x, y } => {
                    match rt.block_on(runtime.handle_pointer_click(
                        compositor.layout_engine(),
                        x,
                        y,
                    )) {
                        Ok((cmd, msg)) => info!(?cmd, %msg, "physical pointer interaction"),
                        Err(e) => warn!(error = %e, "pointer command rejected"),
                    }
                }
                RoutedInput::Key(key) => match key_command(key, &view.snapshot()) {
                    KeyOutcome::Quit => return (runtime, Ok(())),
                    KeyOutcome::Command(cmd) => match rt.block_on(runtime.execute_command(cmd)) {
                        Ok(msg) => info!(%msg, "physical keyboard action"),
                        Err(e) => warn!(error = %e, "keyboard action failed"),
                    },
                    KeyOutcome::Nothing => {}
                },
                RoutedInput::Ignored => {}
            }
        }

        let status = runtime.window_title();
        if status != last_status {
            info!(%status, "mini-app status");
            last_status = status;
        }
    }
}
