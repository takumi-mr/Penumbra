//! DRM/KMS 全画面モード（ADR-0042 / ADR-0056）。
//!
//! X11 / Wayland を使わず、コンポジタの出力を KMS で直接スキャンアウトし、
//! evdev の物理入力だけを `Origin::Human` の操作として受け付ける。
//! 表示と入力は `penumbra_sys_abi` のデバイスの Capability として扱う：起動時に開いたデバイスを
//! `HostPlatform` に渡して Capability にし、描画と入力の読み取りはそれを取得したハンドル経由でだけ行う。

use crate::boot::{BOOT_SPLASH_DURATION, BootSplash};
use crate::cursor::draw_cursor;
use crate::input::{PhysicalInputRouter, RoutedInput};
use crate::workspace::{MiniAppWorkspace, WorkspaceOutcome};
use penumbra_capability::attestation::ApprovalSigner;
use penumbra_compositor::gpu_compositor::{CompositorError, GpuCompositor};
use penumbra_core::runtime_model::StoreError;
use penumbra_hal::display::KmsDisplay;
use penumbra_hal::input::{EvdevSource, InputEvent};
use penumbra_hal::sys_abi::HostPlatform;
use penumbra_scene::boot_screen::boot_screen_frame;
use penumbra_sys_abi::{AbiError, CapHandle, DeviceHal, DisplayInfo};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// 入力待ちの最大時間。AI の非同期な状態変化もこの間隔で描画に反映される。
const FRAME_INTERVAL: Duration = Duration::from_millis(16);

/// KMS モードの起動オプション。
#[derive(Debug, Clone, Default)]
pub struct KmsOptions {
    /// 出力先の DRM デバイス。`None` なら `/dev/dri/card*` から自動で選ぶ。
    pub card: Option<PathBuf>,
    /// 読む入力デバイス（`/dev/input/eventN`）。空なら `/dev/input` のすべてを読み、ホットプラグも追う。
    pub input_devices: Vec<PathBuf>,
}

/// KMS モードの失敗。
#[derive(Debug, thiserror::Error)]
pub enum KmsError {
    #[error("display: {0}")]
    Display(std::io::Error),
    #[error("input: {0}")]
    Input(std::io::Error),
    #[error("device capability: {0}")]
    Device(#[from] AbiError),
    #[error("compositor: {0}")]
    Compositor(#[from] CompositorError),
    #[error("store: {0}")]
    Store(#[from] StoreError),
}

/// 封鎖の前に開いておく KMS モードのデバイス（ADR-0043 / ADR-0056）。
///
/// DRM カードと evdev のデバイスはスレッドを作らずに開けるので、`penumbrad` はこれを開いてから
/// システムコール封鎖をかけ、GPU ドライバの読み込みは封鎖後に行う。開いたデバイスは
/// `HostPlatform` の Capability になり、シェルは取得したハンドル（表示面・入力の読み取り口）だけを持つ。
#[derive(Debug)]
pub struct KmsDevices {
    platform: Arc<HostPlatform>,
    surface: CapHandle,
    input: CapHandle,
    info: DisplayInfo,
}

impl KmsDevices {
    /// 出力先の DRM デバイスと物理入力を開き、Capability として取得する。スレッドは作らない。
    ///
    /// # Errors
    /// ディスプレイまたは入力デバイスを開けない、または取得できない場合。
    pub fn open(options: &KmsOptions) -> Result<Self, KmsError> {
        let screen = match &options.card {
            Some(card) => KmsDisplay::open(card),
            None => KmsDisplay::open_first(),
        }
        .map_err(KmsError::Display)?;
        let input = if options.input_devices.is_empty() {
            EvdevSource::open_all()
        } else {
            EvdevSource::open_paths(&options.input_devices)
        }
        .map_err(KmsError::Input)?;

        // 信頼の起点（ここ）がデバイスの Capability を作り、シェルはそれを取得して使う
        let platform = Arc::new(HostPlatform::new());
        let display_cap = platform.grant_display(Box::new(screen));
        let input_cap = platform.grant_input(Box::new(input));
        let surface = platform.acquire_display_surface(display_cap)?;
        let input = platform.acquire_input_device(input_cap)?;
        let info = platform.display_info(surface)?;
        Ok(Self {
            platform,
            surface,
            input,
            info,
        })
    }

    /// 例: `HDMI-A-1 1920x1080@60 on /dev/dri/card0`。
    #[must_use]
    pub fn mode_summary(&self) -> String {
        self.info.name.clone()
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
    let compositor = rt.block_on(GpuCompositor::new_headless())?;
    info!(
        display = %devices.mode_summary(),
        adapter = %compositor.adapter_info_summary(),
        "KMS mode started: Q quits, A drafts, P publishes, Y approves, N rejects"
    );

    let (workspace, store_handles) = {
        let _guard = rt.enter();
        MiniAppWorkspace::spawn_demo(signer)
    };
    let (workspace, loop_result) = event_loop(rt, &devices, compositor, workspace);
    // 描画ループの結果にかかわらずストアを止める
    rt.block_on(async move {
        workspace.shutdown().await;
        for handle in store_handles {
            let _ = handle.await;
        }
    });
    // デバイスを手放す（表示は起動前のコンソールへ戻る）
    drop(devices);
    loop_result
}

/// 起動画面を表示する。キーかクリックで打ち切り、その入力はミニアプリへ渡さない。
fn show_boot_splash(
    rt: &tokio::runtime::Runtime,
    devices: &KmsDevices,
    compositor: &mut GpuCompositor,
    router: &mut PhysicalInputRouter,
) -> Result<(), KmsError> {
    let KmsDevices {
        platform,
        surface,
        input,
        info,
    } = devices;
    let mut splash = BootSplash::new(Instant::now(), BOOT_SPLASH_DURATION);
    loop {
        let now = Instant::now();
        if splash.is_done(now) {
            return Ok(());
        }
        let frame = boot_screen_frame(info.width, info.height, splash.progress(now))
            .map_err(CompositorError::from)?;
        let rendered = rt.block_on(compositor.render_scene_headless(&frame))?;
        platform.present(*surface, &rendered.rgba_pixels, info.width, info.height)?;
        for event in platform.poll_input(*input, Some(FRAME_INTERVAL))? {
            if matches!(
                router.route(&event),
                RoutedInput::Click { .. } | RoutedInput::Key(_)
            ) {
                splash.skip();
            }
        }
    }
}

fn event_loop(
    rt: &tokio::runtime::Runtime,
    devices: &KmsDevices,
    mut compositor: GpuCompositor,
    mut workspace: MiniAppWorkspace,
) -> (MiniAppWorkspace, Result<(), KmsError>) {
    let KmsDevices {
        platform,
        surface,
        input,
        info,
    } = devices;
    let (width, height) = (info.width, info.height);
    let mut router = PhysicalInputRouter::new(width, height);
    let mut base_frame: Option<Vec<u8>> = None;
    let mut scratch: Vec<u8> = Vec::new();
    let mut needs_present = true;
    let mut last_status = String::new();

    if let Err(e) = show_boot_splash(rt, devices, &mut compositor, &mut router) {
        return (workspace, Err(e));
    }

    loop {
        // 1. 状態か状態表示が変わっていれば GPU で再描画（変化がなければ None）
        compositor.set_status_line(Some(workspace.status_line()));
        let fingerprint = workspace.fingerprint();
        let force = base_frame.is_none();
        if force || compositor.workspace_needs_render(fingerprint, width, height) {
            match rt.block_on(compositor.render_workspace(
                &workspace.app_frames(),
                fingerprint,
                width,
                height,
                force,
            )) {
                Ok(Some(frame)) => {
                    base_frame = Some(frame.rgba_pixels);
                    needs_present = true;
                }
                Ok(None) => {}
                Err(e) => return (workspace, Err(e.into())),
            }
        }

        // 2. カーソルを重ねて表示（垂直同期で待つ）
        if needs_present {
            if let Some(base) = &base_frame {
                scratch.clear();
                scratch.extend_from_slice(base);
                draw_cursor(&mut scratch, (width, height), router.position());
                if let Err(e) = platform.present(*surface, &scratch, width, height) {
                    return (workspace, Err(KmsError::Device(e)));
                }
            }
            needs_present = false;
        }

        // 3. 物理入力を処理
        let events: Vec<InputEvent> = match platform.poll_input(*input, Some(FRAME_INTERVAL)) {
            Ok(events) => events,
            Err(e) => return (workspace, Err(KmsError::Device(e))),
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
                    match rt.block_on(workspace.handle_click(compositor.layout_engine(), x, y)) {
                        Ok(outcome) => info!(?outcome, "physical pointer interaction"),
                        Err(e) => {
                            warn!(error = %e, "pointer command rejected");
                            workspace.report_error(&e);
                        }
                    }
                }
                RoutedInput::Key(key) => match rt.block_on(workspace.handle_key(key)) {
                    Ok(WorkspaceOutcome::Quit) => return (workspace, Ok(())),
                    Ok(outcome) => info!(?outcome, "physical keyboard action"),
                    Err(e) => {
                        warn!(error = %e, "keyboard action failed");
                        workspace.report_error(&e);
                    }
                },
                RoutedInput::Ignored => {}
            }
        }

        let status = workspace.window_title();
        if status != last_status {
            info!(%status, "mini-app status");
            last_status = status;
        }
    }
}
