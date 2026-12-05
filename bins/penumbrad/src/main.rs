use penumbra_capability::attestation::{ApprovalSigner, DeviceRegistry};
use penumbra_capability::storage::ImageStorage;
use penumbra_capability::{CapabilityAuthority, CapabilityManifest, Caveat, SideEffectLevel};
use penumbra_console::{ApprovalConsole, ApprovalConsoleServer, run_console_client};
use penumbra_core::core_types::StateDomain;
use penumbra_core::runtime_model::{DispatchOutcome, StoreEvent};
use penumbra_demo::{WorkspaceAction, WorkspaceDomain};
use penumbra_hal::hypervisor::{HypervisorKind, HypervisorStatus};
use penumbra_hal::signer::SoftwareSigner;
use penumbra_hal::storage::HostImageStorage;
use penumbra_hal::windows_hello::{APPROVAL_KEY_NAME, WindowsHelloHelper, WindowsHelloSigner};
use penumbra_lockdown::{LockdownError, LockdownMode, LockdownPolicy};
use penumbra_mcp::McpRouter;
#[cfg(unix)]
use penumbra_microvm::VmmFactory;
use penumbra_sandbox::{
    EmulationPolicy, ImageFormat, SandboxError, SandboxImage, SandboxLimits, SandboxRegistry,
    SandboxSpec, SandboxTier, TierAvailability, UnavailableBackend, WorkloadClass,
};
#[cfg(feature = "shell")]
use penumbra_shell::run_mini_app_window;
use penumbra_store::{OsCoreStore, StoreConfig, StoreHandle};
use penumbra_wasm::{EmulatedWasmBackend, EmulatorConfig, PureWasmBackend, WasmSandboxEngine};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

mod init;
#[cfg(feature = "microvm-demo")]
mod microvm_demo;
#[cfg(feature = "sync")]
mod sync;

/// `RUST_LOG` 未指定時のログフィルタ。`penumbrad` とリポジトリ内の全クレートを `info` で出力する。
const DEFAULT_LOG_FILTER: &str = "penumbrad=info,penumbra_capability=info,penumbra_core=info,penumbra_store=info,penumbra_mcp=info,penumbra_sandbox=info,penumbra_microvm=info,penumbra_wasm=info,penumbra_console=info,penumbra_shell=info,penumbra_net=info,penumbra_vfs=info,penumbra_lockdown=info,penumbra_sync=info";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // PID 1（initramfs の /init）なら、封鎖より前に疑似ファイルシステムをマウントする（ADR-0046）
    let pid1 = init::is_pid1();
    if pid1 {
        if let Err(e) = init::prepare() {
            init::fatal(e);
        }
    }

    let result = run();
    if pid1 {
        // PID 1 は終了できないので、結果を表示して電源を切る
        match &result {
            Ok(()) => println!("penumbrad (PID 1): finished; powering off"),
            Err(e) => eprintln!("penumbrad (PID 1): {e}; powering off"),
        }
        init::power_off();
    }
    result
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let is_mcp_stdio = args.iter().any(|a| a == "--mcp-stdio");

    // --mcp-stdio 時は JSON-RPC 2.0 用の stdout を汚さないようログを stderr へ強制出力する
    if is_mcp_stdio {
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| DEFAULT_LOG_FILTER.into()),
            )
            .init();
    } else {
        tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| DEFAULT_LOG_FILTER.into()),
            )
            .init();
    }

    // 同期モードの身元とストレージは封鎖の前に開く（ADR-0053）
    let sync_setup = sync_setup(&args).unwrap_or_else(|e| init::fatal(e));
    if sync_setup.as_ref().is_some_and(SyncSetup::show_fingerprint) {
        return Ok(());
    }
    let sync_paths = sync_setup
        .as_ref()
        .map(SyncSetup::read_write_paths)
        .unwrap_or_default();

    // 封鎖後は /proc・/sys（cgroup の CPU 上限など）を読めないため、ワーカー数は先に決める
    let worker_threads = std::thread::available_parallelism().map_or(1, usize::from);
    let is_mini_app = args.iter().any(|a| a == "--mini-app");
    let is_kms = args.iter().any(|a| a == "--kms");
    let is_microvm_demo = args.iter().any(|a| a == "--microvm-demo");
    // VM の起動には exec が要るが、封鎖は黙って外さない（ADR-0098）
    if is_microvm_demo && !matches!(lockdown_mode(&args), Ok(LockdownMode::Off)) {
        init::fatal(
            "--microvm-demo starts an external VMM, which the syscall lockdown forbids: \
             pass --no-lockdown",
        );
    }

    // ハードウェア仮想化の有無（microVM 層、ADR-0060 / ADR-0065）。封鎖後は /dev/kvm を開けないため、
    // 封鎖の前に検出し、開いたデバイスをホストが保持する。
    let hypervisor = penumbra_hal::hypervisor::probe();
    match &hypervisor.status {
        HypervisorStatus::Available(kind) => {
            info!(%kind, "hardware virtualization available");
        }
        HypervisorStatus::Unavailable { reason } => {
            warn!(%reason, "hardware virtualization unavailable; the microVM sandbox tier is off");
        }
    }
    for detail in &hypervisor.details {
        info!(%detail, "virtualization interface");
    }
    let hypervisor_status = hypervisor.status;
    // デバイスはプロセスの終わりまで保持する（microVM 層が使う）
    let hypervisor_device = hypervisor.device;
    info!(
        held = hypervisor_device.is_some(),
        "hypervisor device handle"
    );
    let microvm_setup = MicroVmSetup::from_args(&args);
    // エミュレータ層のモジュールとイメージ置き場（ADR-0090 / ADR-0102）。封鎖後はファイルを
    // 読めないため、ここで用意する
    let emulator = load_emulator(&args).unwrap_or_else(|e| init::fatal(e));

    // KMS モードの表示・入力デバイスは封鎖の前に開く（スレッドは作らない、ADR-0043）
    let kms_devices = if is_kms {
        match open_kms_devices(&args) {
            Ok(devices) => Some(devices),
            Err(e) => init::fatal(format_args!("--kms: {e}")),
        }
    } else {
        None
    };

    // 署名デバイスのうち封鎖の前に開く必要があるもの（ADR-0100 / ADR-0101）。スレッドは作らない
    let prepared = prepare_attestation(&args).unwrap_or_else(|e| init::fatal(e));

    if is_mini_app {
        // ウィンドウモードは GPU ドライバ・X11 / Wayland を使うため封鎖対象外
        warn!("syscall lockdown is not applied in --mini-app (windowed) mode");
    } else {
        // tokio ランタイム（ワーカースレッド）と GPU ドライバの読み込みより前に適用する必要がある。
        // KMS モードはデバイスと GPU ドライバのパスだけを許可し、それ以外はファイルアクセス全面禁止。
        // PID 1 は処理の終わりに電源を切るため、電源オフだけを許可する（ADR-0046）
        let policy = |mode| {
            let mut policy = if is_kms {
                LockdownPolicy::display_session(mode)
            } else {
                LockdownPolicy::deny_all_filesystem(mode)
            };
            // 同期のエッジがマウントする --vfs-root だけは読み書きを許可する
            policy.read_write_paths.extend(sync_paths.iter().cloned());
            // PID 1 イメージでは、そのイメージで採取したシステムコールの許可リストも重ねる（ADR-0085）
            if init::is_pid1() {
                policy.with_power_off().with_syscall_allowlist()
            } else {
                policy
            }
        };
        // TCP は承認コンソールのポートだけを許可する（Landlock ABI v4、ADR-0084）
        let (tcp_bind, tcp_connect) = tcp_ports(&args, is_mcp_stdio || sync_setup.is_some())
            .unwrap_or_else(|e| init::fatal(e));
        let policy = |mode| {
            let mut policy = policy(mode);
            policy.tcp_bind_ports.clone_from(&tcp_bind);
            policy.tcp_connect_ports.clone_from(&tcp_connect);
            policy
        };
        if let Err(e) = lockdown_mode(&args).and_then(|mode| apply_lockdown(&policy(mode))) {
            init::fatal(e);
        }
    }

    let signer = approval_signer(&args, prepared).unwrap_or_else(|e| init::fatal(e));

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .enable_all()
        .build()?;

    if is_mini_app {
        return run_mini_app(&rt, signer);
    }
    if let Some(devices) = kms_devices {
        return run_kms(&rt, signer, devices);
    }

    rt.block_on(async move {
        if let Some(setup) = sync_setup {
            let user_id = arg_value(&args, "--user").unwrap_or_else(|| "human".to_string());
            let approval_addr =
                arg_value(&args, "--approval-addr").unwrap_or_else(|| DEFAULT_APPROVAL_ADDR.into());
            run_sync(setup, user_id, approval_addr, signer).await
        } else if is_mcp_stdio {
            let approval_addr =
                arg_value(&args, "--approval-addr").unwrap_or_else(|| DEFAULT_APPROVAL_ADDR.into());
            let user_id = arg_value(&args, "--user").unwrap_or_else(|| "human".to_string());
            run_mcp_stdio(approval_addr, user_id, signer).await
        } else if let Some(addr) = arg_value(&args, "--approve-console") {
            let token = arg_value(&args, "--token");
            run_console_client(&penumbra_hal_net::HostNetwork, &addr, token.as_deref())
                .await
                .map_err(Into::into)
        } else if args.iter().any(|a| a == "--interactive") {
            let user_id = arg_value(&args, "--user").unwrap_or_else(|| "human".to_string());
            run_interactive_console(user_id, signer).await
        } else if is_microvm_demo {
            run_microvm_demo(hypervisor_status, microvm_setup, emulator).await
        } else {
            run_core_boot_demo(signer, hypervisor_status, microvm_setup, emulator).await
        }
    })
}

#[cfg(feature = "microvm-demo")]
use microvm_demo::run as run_microvm_demo;

#[cfg(not(feature = "microvm-demo"))]
fn run_microvm_demo(
    _hypervisor_status: HypervisorStatus,
    _microvm_setup: Option<MicroVmSetup>,
    _emulator: Option<EmulatorSetup>,
) -> std::future::Ready<Result<(), Box<dyn std::error::Error>>> {
    std::future::ready(Err(
        "--microvm-demo is not available: penumbrad was built without the `microvm-demo` feature"
            .into(),
    ))
}

#[cfg(feature = "sync")]
use sync::SyncSetup;

#[cfg(feature = "sync")]
fn sync_setup(args: &[String]) -> Result<Option<SyncSetup>, String> {
    SyncSetup::from_args(args)
}

#[cfg(feature = "sync")]
async fn run_sync(
    setup: SyncSetup,
    user_id: String,
    approval_addr: String,
    signer: Option<Arc<dyn ApprovalSigner>>,
) -> Result<(), Box<dyn std::error::Error>> {
    setup.run(user_id, approval_addr, signer).await
}

/// `sync` feature なしのビルド（PID 1 イメージなど）では同期モードを使えない。
#[cfg(not(feature = "sync"))]
#[derive(Debug)]
enum SyncSetup {}

#[cfg(not(feature = "sync"))]
impl SyncSetup {
    fn show_fingerprint(&self) -> bool {
        match *self {}
    }

    fn read_write_paths(&self) -> Vec<std::path::PathBuf> {
        match *self {}
    }
}

#[cfg(not(feature = "sync"))]
fn sync_setup(args: &[String]) -> Result<Option<SyncSetup>, String> {
    if args.iter().any(|a| a.starts_with("--sync-")) {
        Err("sync is not available: penumbrad was built without the `sync` feature".into())
    } else {
        Ok(None)
    }
}

#[cfg(not(feature = "sync"))]
#[expect(
    clippy::needless_pass_by_value,
    reason = "the setup is uninhabited without the sync feature"
)]
fn run_sync(
    setup: SyncSetup,
    _user_id: String,
    _approval_addr: String,
    _signer: Option<Arc<dyn ApprovalSigner>>,
) -> std::future::Ready<Result<(), Box<dyn std::error::Error>>> {
    match setup {}
}

pub(crate) fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2)
        .find(|pair| pair[0] == flag)
        .map(|pair| pair[1].clone())
}

/// `--no-lockdown` / `--lockdown=<off|best-effort|strict>` / `--lockdown <mode>` を解釈する。
/// 指定がなければ `best-effort`（ADR-0040）。
/// 承認コンソールの既定の待ち受けアドレス（ループバックの一時ポート）。
const DEFAULT_APPROVAL_ADDR: &str = "127.0.0.1:0";

/// 封鎖後に使う TCP のポート：`(bind, connect)`（ADR-0084）。
///
/// - `--mcp-stdio` と同期モードは承認コンソールを `--approval-addr` で待ち受ける（既定は一時ポート `0`）。
/// - `--approve-console <addr>` はそのポートへ接続する。
///
/// それ以外のモードは TCP を使わないので、どちらも空（すべて拒否）。同期の QUIC は UDP なので
/// Landlock の対象外。
fn tcp_ports(args: &[String], serves_console: bool) -> Result<(Vec<u16>, Vec<u16>), String> {
    if serves_console {
        let addr =
            arg_value(args, "--approval-addr").unwrap_or_else(|| DEFAULT_APPROVAL_ADDR.into());
        return Ok((vec![port_of(&addr, "--approval-addr")?], Vec::new()));
    }
    if let Some(addr) = arg_value(args, "--approve-console") {
        return Ok((Vec::new(), vec![port_of(&addr, "--approve-console")?]));
    }
    Ok((Vec::new(), Vec::new()))
}

/// `host:port` / `[v6]:port` のポート。
fn port_of(addr: &str, flag: &str) -> Result<u16, String> {
    addr.rsplit_once(':')
        .and_then(|(_, port)| port.parse().ok())
        .ok_or_else(|| format!("{flag}: '{addr}' has no port"))
}

fn lockdown_mode(args: &[String]) -> Result<LockdownMode, LockdownError> {
    if args.iter().any(|a| a == "--no-lockdown") {
        return Ok(LockdownMode::Off);
    }
    if let Some(mode) = args.iter().find_map(|a| a.strip_prefix("--lockdown=")) {
        return mode.parse();
    }
    arg_value(args, "--lockdown").map_or(Ok(LockdownMode::default()), |m| m.parse())
}

/// ウィンドウモードのミニアプリ（`shell` feature）。
#[cfg(feature = "shell")]
fn run_mini_app(
    rt: &tokio::runtime::Runtime,
    signer: Option<Arc<dyn ApprovalSigner>>,
) -> Result<(), Box<dyn std::error::Error>> {
    run_mini_app_window(rt, signer)?;
    Ok(())
}

#[cfg(not(feature = "shell"))]
fn run_mini_app(
    _rt: &tokio::runtime::Runtime,
    _signer: Option<Arc<dyn ApprovalSigner>>,
) -> Result<(), Box<dyn std::error::Error>> {
    Err("--mini-app is not available: penumbrad was built without the `shell` feature".into())
}

/// DRM/KMS 全画面モードの表示・入力デバイス（ADR-0042）。Linux で `shell` feature が
/// 有効なときだけ値を作れる。
#[cfg(all(target_os = "linux", feature = "shell"))]
type KmsDevices = penumbra_shell::kms::KmsDevices;
#[cfg(not(all(target_os = "linux", feature = "shell")))]
#[derive(Debug, Clone, Copy)]
enum KmsDevices {}

/// `--kms-card <path>` で出力先、`--input-device <path>`（複数可。省略時は `/dev/input` のすべて）で入力を指定して
/// KMS モードのデバイスを開く。封鎖の前に呼ぶ（ADR-0043）。
#[cfg(all(target_os = "linux", feature = "shell"))]
fn open_kms_devices(args: &[String]) -> Result<KmsDevices, String> {
    let options = penumbra_shell::kms::KmsOptions {
        card: arg_value(args, "--kms-card").map(std::path::PathBuf::from),
        input_devices: args
            .windows(2)
            .filter(|pair| pair[0] == "--input-device")
            .map(|pair| std::path::PathBuf::from(&pair[1]))
            .collect(),
    };
    let devices = KmsDevices::open(&options).map_err(|e| e.to_string())?;
    info!(display = %devices.mode_summary(), "KMS devices opened");
    Ok(devices)
}

#[cfg(not(all(target_os = "linux", feature = "shell")))]
fn open_kms_devices(_args: &[String]) -> Result<KmsDevices, String> {
    Err("DRM/KMS output needs Linux and the `shell` feature".to_string())
}

/// DRM/KMS 全画面モード（ADR-0042）を、開いておいたデバイスで実行する。
#[cfg(all(target_os = "linux", feature = "shell"))]
fn run_kms(
    rt: &tokio::runtime::Runtime,
    signer: Option<Arc<dyn ApprovalSigner>>,
    devices: KmsDevices,
) -> Result<(), Box<dyn std::error::Error>> {
    // Debug 表記ではなく原因の説明を表示する
    penumbra_shell::kms::run_mini_app_kms(rt, signer, devices)
        .map_err(|e| format!("--kms: {e}").into())
}

#[cfg(not(all(target_os = "linux", feature = "shell")))]
fn run_kms(
    _rt: &tokio::runtime::Runtime,
    _signer: Option<Arc<dyn ApprovalSigner>>,
    devices: KmsDevices,
) -> Result<(), Box<dyn std::error::Error>> {
    match devices {}
}

/// 承認署名器を選ぶ起動の指定。同時に指定できるのは 1 つだけ。
const ATTESTATION_FLAGS: [&str; 4] = [
    "--dev-attestation",
    "--secure-enclave-attestation",
    "--tpm-attestation",
    "--windows-hello-attestation",
];

/// 封鎖の前に開いた署名デバイス。
enum PreparedAttestation {
    /// 封鎖の後で作る署名器（なしを含む）。
    Later,
    /// 起動済みの Windows Hello のヘルパー。鍵は後で開く（本人確認の画面を待つ）。
    WindowsHello(WindowsHelloHelper),
    /// 開き終えた署名器。
    Ready(Arc<dyn ApprovalSigner>),
}

/// 署名器の指定を確かめ、封鎖の後では開けないもの（Windows Hello のヘルパーの起動、TPM の
/// デバイス・鍵ファイル・端末）を開く。
fn prepare_attestation(args: &[String]) -> Result<PreparedAttestation, String> {
    let chosen: Vec<&str> = ATTESTATION_FLAGS
        .into_iter()
        .filter(|flag| args.iter().any(|a| a == flag))
        .collect();
    match chosen.as_slice() {
        ["--windows-hello-attestation"] => WindowsHelloHelper::spawn()
            .map(PreparedAttestation::WindowsHello)
            .map_err(|e| e.to_string()),
        ["--tpm-attestation"] => tpm_signer(args).map(PreparedAttestation::Ready),
        [] | [_] => Ok(PreparedAttestation::Later),
        _ => Err(format!("{} are exclusive", chosen.join(" and "))),
    }
}

/// `--tpm-attestation`（Linux、ADR-0101）。`--tpm-device`（既定 `/dev/tpmrm0`）と
/// `--tpm-key`（既定 `~/.config/penumbra/tpm-approval.key`）を指定できる。
#[cfg(target_os = "linux")]
fn tpm_signer(args: &[String]) -> Result<Arc<dyn ApprovalSigner>, String> {
    use penumbra_hal::tpm::{DeviceTransport, TerminalPinPrompt, TpmSigner};
    use std::path::PathBuf;

    // KMS モードのキー入力は端末にも届くので、PIN を端末で受け取れない
    if args.iter().any(|a| a == "--kms") {
        return Err("--tpm-attestation cannot be used with --kms yet".to_string());
    }
    let device = arg_value(args, "--tpm-device").unwrap_or_else(|| "/dev/tpmrm0".to_string());
    let key_file = match arg_value(args, "--tpm-key") {
        Some(path) => PathBuf::from(path),
        None => penumbra_hal::secret::user_directory()
            .map_err(|e| format!("--tpm-attestation: {e} (pass --tpm-key)"))?
            .join("tpm-approval.key"),
    };
    let prompt = TerminalPinPrompt::open()
        .map_err(|e| format!("--tpm-attestation needs a terminal for the PIN: {e}"))?;
    let transport = DeviceTransport::open(std::path::Path::new(&device))
        .map_err(|e| format!("{device}: {e} (access usually needs the 'tss' group)"))?;
    let signer = TpmSigner::open(Box::new(transport), &key_file, Box::new(prompt))
        .map_err(|e| e.to_string())?;
    info!(
        device = %signer.device_id(),
        key_file = %key_file.display(),
        created = signer.created_key(),
        "using a TPM approval key: each irreversible approval asks for its PIN on this terminal"
    );
    Ok(Arc::new(signer))
}

#[cfg(not(target_os = "linux"))]
fn tpm_signer(_args: &[String]) -> Result<Arc<dyn ApprovalSigner>, String> {
    Err("--tpm-attestation is available on Linux only".to_string())
}

/// 起動の指定に応じて承認署名器を作る。`--tpm-attestation`（Linux、ADR-0101）、
/// `--windows-hello-attestation`（Windows と WSL、ADR-0100）、
/// `--secure-enclave-attestation`（macOS、ADR-0096）、`--dev-attestation`（開発用のソフトウェア鍵）。
fn approval_signer(
    args: &[String],
    prepared: PreparedAttestation,
) -> Result<Option<Arc<dyn ApprovalSigner>>, String> {
    match prepared {
        PreparedAttestation::Later => {}
        PreparedAttestation::Ready(signer) => return Ok(Some(signer)),
        PreparedAttestation::WindowsHello(helper) => {
            let signer =
                WindowsHelloSigner::open(helper, APPROVAL_KEY_NAME).map_err(|e| e.to_string())?;
            info!(
                device = %signer.device_id(),
                "using the Windows Hello approval key: each irreversible approval asks for the PIN or biometrics"
            );
            return Ok(Some(Arc::new(signer)));
        }
    }
    if args.iter().any(|a| a == "--secure-enclave-attestation") {
        return secure_enclave_signer().map(Some);
    }
    dev_signer(args)
}

#[cfg(target_os = "macos")]
fn secure_enclave_signer() -> Result<Arc<dyn ApprovalSigner>, String> {
    let signer =
        penumbra_hal::secure_enclave::SecureEnclaveSigner::generate().map_err(|e| e.to_string())?;
    info!(
        device = %signer.device_id(),
        "using a Secure Enclave approval key: each irreversible approval asks for Touch ID or the password"
    );
    Ok(Arc::new(signer))
}

#[cfg(not(target_os = "macos"))]
fn secure_enclave_signer() -> Result<Arc<dyn ApprovalSigner>, String> {
    Err("--secure-enclave-attestation is available on macOS only".to_string())
}

/// `--dev-attestation` 指定時だけ、承認署名用のソフトウェア鍵を生成する（ADR-0041）。
/// 本人確認を伴わない開発専用の鍵。指定がなければ `Irreversible` な Effect は承認できない。
fn dev_signer(args: &[String]) -> Result<Option<Arc<dyn ApprovalSigner>>, String> {
    if !args.iter().any(|a| a == "--dev-attestation") {
        info!(
            "no approval signing device configured: irreversible effects cannot be approved \
             (pass --dev-attestation for a development key)"
        );
        return Ok(None);
    }
    let signer = SoftwareSigner::generate().map_err(|e| e.to_string())?;
    warn!(
        device = %signer.device_id(),
        "using an in-memory development approval key: irreversible approvals are NOT hardware-attested"
    );
    Ok(Some(Arc::new(signer)))
}

/// 承認者 `approver` の署名デバイスを登録したストア設定。
pub(crate) fn store_config(
    approver: &str,
    signer: Option<&Arc<dyn ApprovalSigner>>,
) -> StoreConfig {
    let mut approval_devices = DeviceRegistry::new();
    if let Some(signer) = signer {
        approval_devices
            .register_signer(approver, signer.as_ref())
            .expect("a fresh registry accepts the first device");
    }
    StoreConfig {
        approval_devices,
        ..StoreConfig::default()
    }
}

/// プロセスを封鎖する。ヘッドレスモードはファイルシステムアクセス全面禁止
/// （`deny_all_filesystem`）、KMS モードはデバイスと GPU ドライバのパスだけを許可する
/// （`display_session`、ADR-0043）。
fn apply_lockdown(policy: &LockdownPolicy) -> Result<(), LockdownError> {
    let report = penumbra_lockdown::apply(policy)?;
    match policy.mode {
        LockdownMode::Off => warn!("syscall lockdown disabled (--no-lockdown)"),
        _ if report.is_fully_enforced() => info!(%report, "syscall lockdown enforced"),
        _ => warn!(%report, "syscall lockdown only partially enforced on this host"),
    }
    Ok(())
}

/// 外部 LLM クライアントから stdio JSON-RPC 2.0 で接続できる MCP サーバーモード。
/// 並行してループバック専用の認証付き承認コンソールを起動し、別ターミナルから人間承認を受け付ける。
async fn run_mcp_stdio(
    approval_addr: String,
    user_id: String,
    signer: Option<Arc<dyn ApprovalSigner>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let authority = Arc::new(CapabilityAuthority::new_ephemeral(
        "penumbra-kernel",
        penumbra_hal::env::system(),
    ));
    let (store, loop_handle) = OsCoreStore::<WorkspaceDomain>::spawn_with_config(
        authority.clone(),
        1,
        256,
        store_config(&user_id, signer.as_ref()),
    );

    let manifest = CapabilityManifest {
        task_name: "External MCP Client Session".to_string(),
        justification: "Interactive AI session via stdio MCP".to_string(),
        requested_subject: "mcp-agent".to_string(),
        requested_actions: [
            "workspace.inspect_summary",
            "workspace.add_task",
            "workspace.toggle_task",
            "workspace.set_release_note",
            "workspace.publish_release",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        resource_prefix: "/workspace".to_string(),
        max_side_effect: SideEffectLevel::Irreversible,
        ttl_ms: 3_600_000,
        max_effect_budget: 50,
    };
    let token = authority.approve_manifest(&manifest);
    let router = McpRouter::new(store.clone());

    let shutdown = CancellationToken::new();
    let mut console = ApprovalConsole::new(store.clone(), user_id);
    if let Some(signer) = signer {
        console = console.with_signer(signer);
    }
    let auth_token = ApprovalConsoleServer::<WorkspaceDomain>::generate_ephemeral_token(
        authority.environment().entropy.as_ref(),
    );
    let server = ApprovalConsoleServer::bind(
        &penumbra_hal_net::HostNetwork,
        &approval_addr,
        console,
        Some(auth_token.clone()),
    )
    .await?;
    let bound_addr = server.local_addr();
    let server_handle = server.spawn(shutdown.clone());

    eprintln!(
        "[Penumbra] Approval Console listening on {bound_addr}\n\
         [Penumbra] Connect from another terminal:\n\
         \x20 cargo run -p penumbrad -- --approve-console {bound_addr} --token {auth_token}"
    );
    info!("Penumbra MCP stdio server ready (domain=workspace)");

    router.serve_stdio("mcp-agent".to_string(), token).await?;
    shutdown.cancel();
    let _ = server_handle.await;
    store.shutdown().await;
    let _ = loop_handle.await;
    Ok(())
}

/// 単体でローカル対話型承認コンソールを起動するモード。
async fn run_interactive_console(
    user_id: String,
    signer: Option<Arc<dyn ApprovalSigner>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let authority = Arc::new(CapabilityAuthority::new_ephemeral(
        "penumbra-kernel",
        penumbra_hal::env::system(),
    ));
    let (store, loop_handle) = OsCoreStore::<WorkspaceDomain>::spawn_with_config(
        authority,
        1,
        256,
        store_config(&user_id, signer.as_ref()),
    );
    let mut console = ApprovalConsole::new(store.clone(), user_id);
    if let Some(signer) = signer {
        console = console.with_signer(signer);
    }
    let cancel = CancellationToken::new();
    console
        .serve_stream(tokio::io::stdin(), tokio::io::stdout(), cancel)
        .await?;
    store.shutdown().await;
    let _ = loop_handle.await;
    Ok(())
}

/// microVM 層の設定（`--firecracker-bin` / `--vfkit-bin` / `--vm-images` / `--vm-work-root`）。
/// VMM は検出したハイパーバイザで決まる：KVM は Firecracker、Hypervisor.framework は vfkit
/// （ADR-0099）。封鎖後の `exec` は禁止されているため（ADR-0040 / ADR-0067）、実 VM を起動するには
/// `--no-lockdown` か将来の特権ランチャー経由で動かす必要がある。
#[derive(Debug, Clone)]
struct MicroVmSetup {
    #[cfg_attr(not(unix), allow(dead_code))]
    firecracker_bin: Option<PathBuf>,
    #[cfg_attr(not(unix), allow(dead_code))]
    vfkit_bin: Option<PathBuf>,
    #[cfg_attr(not(unix), allow(dead_code))]
    images_root: PathBuf,
    #[cfg_attr(not(unix), allow(dead_code))]
    work_root: PathBuf,
}

impl MicroVmSetup {
    fn from_args(args: &[String]) -> Option<Self> {
        let firecracker_bin = arg_value(args, "--firecracker-bin").map(PathBuf::from);
        let vfkit_bin = arg_value(args, "--vfkit-bin").map(PathBuf::from);
        let images_root = PathBuf::from(arg_value(args, "--vm-images")?);
        let work_root = arg_value(args, "--vm-work-root")
            .map_or_else(|| std::env::temp_dir().join("penumbra-vm"), PathBuf::from);
        Some(Self {
            firecracker_bin,
            vfkit_bin,
            images_root,
            work_root,
        })
    }
}

/// `--emulator-module` で読み込むエミュレータの Wasm モジュールの上限。
const MAX_EMULATOR_MODULE_BYTES: u64 = 256 << 20;

/// エミュレータ層の設定（`--emulator-module` と `--vm-images`）。
#[derive(Debug)]
struct EmulatorSetup {
    module: Vec<u8>,
    /// マニフェストが名前で指すファイルの置き場。microVM 層と同じ `--vm-images`（ADR-0102）。
    images: Option<Arc<dyn ImageStorage>>,
}

/// `--emulator-module <path>` のエミュレータを読み込む。指定がなければエミュレータ層は使えない。
fn load_emulator(args: &[String]) -> Result<Option<EmulatorSetup>, String> {
    let Some(path) = arg_value(args, "--emulator-module") else {
        return Ok(None);
    };
    let module = penumbra_hal::storage::read_startup_file(path.as_ref(), MAX_EMULATOR_MODULE_BYTES)
        .map_err(|e| format!("--emulator-module {path}: {e}"))?;
    let images = arg_value(args, "--vm-images")
        .map(|dir| {
            HostImageStorage::new(&dir)
                .map(|storage| Arc::new(storage) as Arc<dyn ImageStorage>)
                .map_err(|e| format!("--vm-images {dir}: {e}"))
        })
        .transpose()?;
    Ok(Some(EmulatorSetup { module, images }))
}

/// 検出済みのハイパーバイザ状態と VMM 設定から `SandboxRegistry` を構築する（ADR-0064 / ADR-0067）。
fn build_sandbox_registry<D: StateDomain>(
    store: StoreHandle<D>,
    hypervisor_status: &HypervisorStatus,
    microvm_setup: Option<MicroVmSetup>,
    emulator: Option<EmulatorSetup>,
) -> Result<SandboxRegistry, Box<dyn std::error::Error>> {
    let mut registry = SandboxRegistry::new();
    let engine = WasmSandboxEngine::new()?;
    registry.register(Arc::new(PureWasmBackend::new(engine, store.clone())));

    match hypervisor_status {
        HypervisorStatus::Unavailable { reason } => {
            registry.register(Arc::new(UnavailableBackend::new(
                SandboxTier::HardwareMicroVm,
                reason.clone(),
            )));
        }
        HypervisorStatus::Available(kind) => {
            register_microvm_backend(&mut registry, store.clone(), *kind, microvm_setup);
        }
    }

    match emulator {
        Some(EmulatorSetup {
            module,
            images: Some(images),
        }) => registry.register(Arc::new(EmulatedWasmBackend::new(
            EmulatorConfig::default(),
            &module,
            store,
            images,
            penumbra_hal::env::system().clock,
        )?)),
        other => {
            let reason = if other.is_some() {
                "no image store is configured (pass --vm-images)"
            } else {
                "no emulator module is configured (pass --emulator-module)"
            };
            registry.register(Arc::new(UnavailableBackend::new(
                SandboxTier::EmulatedWasm,
                reason,
            )));
        }
    }

    for row in registry.status() {
        match row.availability {
            TierAvailability::Available => {
                if let Some(caveat) = row.caveat {
                    warn!(tier = %row.tier, %caveat, "sandbox tier available");
                } else {
                    info!(tier = %row.tier, "sandbox tier available");
                }
            }
            TierAvailability::Unavailable { reason } => {
                info!(tier = %row.tier, %reason, "sandbox tier unavailable");
            }
        }
    }
    Ok(registry)
}

#[cfg(unix)]
fn register_microvm_backend<D: StateDomain>(
    registry: &mut SandboxRegistry,
    store: StoreHandle<D>,
    kind: HypervisorKind,
    setup: Option<MicroVmSetup>,
) {
    let (factory, images_root): (Arc<dyn VmmFactory>, PathBuf) = match (kind, setup) {
        (
            HypervisorKind::Kvm,
            Some(MicroVmSetup {
                firecracker_bin: Some(binary),
                images_root,
                work_root,
                ..
            }),
        ) => (
            Arc::new(penumbra_vmm_firecracker::FirecrackerFactory::new(
                penumbra_vmm_firecracker::FirecrackerConfig { binary, work_root },
            )),
            images_root,
        ),
        (
            HypervisorKind::Hvf,
            Some(MicroVmSetup {
                vfkit_bin: Some(binary),
                images_root,
                work_root,
                ..
            }),
        ) => {
            warn!("the vfkit driver has not passed the VMM conformance suite (ADR-0099)");
            (
                Arc::new(penumbra_vmm_vfkit::VfkitFactory::new(
                    penumbra_vmm_vfkit::VfkitConfig { binary, work_root },
                )),
                images_root,
            )
        }
        (kind, _) => {
            let reason = match kind {
                HypervisorKind::Kvm => {
                    "kvm is available, but no VMM is configured (pass --firecracker-bin and --vm-images)"
                        .to_string()
                }
                HypervisorKind::Hvf => {
                    "hvf is available, but no VMM is configured (pass --vfkit-bin and --vm-images)"
                        .to_string()
                }
                // 検出はできても、載せる VMM がない（ADR-0097）
                HypervisorKind::Whp => {
                    format!("{kind} is available, but there is no microVM backend for it yet")
                }
            };
            registry.register(Arc::new(UnavailableBackend::new(
                SandboxTier::HardwareMicroVm,
                reason,
            )));
            return;
        }
    };
    registry.register(Arc::new(penumbra_microvm::MicroVmBackend::new(
        factory,
        store,
        images_root,
    )));
}

#[cfg(not(unix))]
fn register_microvm_backend<D: StateDomain>(
    registry: &mut SandboxRegistry,
    _store: StoreHandle<D>,
    kind: HypervisorKind,
    _setup: Option<MicroVmSetup>,
) {
    registry.register(Arc::new(UnavailableBackend::new(
        SandboxTier::HardwareMicroVm,
        format!("{kind} is available, but the microVM backends are only supported on Unix hosts"),
    )));
}

/// Penumbra OS コアの4大原則を一気通貫で実証するブートデモ。
async fn run_core_boot_demo(
    signer: Option<Arc<dyn ApprovalSigner>>,
    hypervisor_status: HypervisorStatus,
    microvm_setup: Option<MicroVmSetup>,
    emulator: Option<EmulatorSetup>,
) -> Result<(), Box<dyn std::error::Error>> {
    const APPROVER: &str = "takumi";
    println!("=== Penumbra AI-Native OS Core Runtime Boot Sequence ===");

    // 1. Root of Trust & OsCoreStore 起動（承認者の署名デバイスを登録）
    let authority = Arc::new(CapabilityAuthority::new_ephemeral(
        "penumbra-kernel",
        penumbra_hal::env::system(),
    ));
    let (store, loop_handle) = OsCoreStore::<WorkspaceDomain>::spawn_with_config(
        authority.clone(),
        1,
        256,
        store_config(APPROVER, signer.as_ref()),
    );
    let mut events = store.subscribe_events();
    let registry =
        build_sandbox_registry(store.clone(), &hypervisor_status, microvm_setup, emulator)?;
    let wasm_backend = registry.select(WorkloadClass::ToolOrAgent, EmulationPolicy::Refuse)?;

    // 2. 事前宣言型 Capability マニフェストの承認
    let manifest = CapabilityManifest {
        task_name: "Prepare v1.0 Release".to_string(),
        justification: "Draft release notes and prepare deployment inside ShadowBranch".to_string(),
        requested_subject: "agent-release-bot".to_string(),
        requested_actions: [
            "workspace.inspect_summary",
            "workspace.add_task",
            "workspace.set_release_note",
            "workspace.publish_release",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        resource_prefix: "/workspace".to_string(),
        max_side_effect: SideEffectLevel::Irreversible,
        ttl_ms: 60_000,
        max_effect_budget: 20,
    };
    println!(
        "[1] Capability Manifest approved (risk_score={}/100)",
        manifest.risk_score()
    );
    let root_token = authority.approve_manifest(&manifest);

    // 3. サブエージェント向け縮小委譲（Attenuation）：Reversible 以下のみ許可
    let sub_token = root_token
        .attenuate(Caveat::MaxSideEffect(SideEffectLevel::Reversible))?
        .attenuate(Caveat::BoundSubject("wasm-draft-helper".to_string()))?;
    println!("[2] Attenuated sub-agent token minted (max_side_effect=Reversible)");

    // 4. Wasmtime サンドボックス内で AI ツールを実行（Capability はホスト側へ封じ込め）
    let cmd_json = r#"{"tool":"workspace.set_release_note","args":{"note":"v1.0: Capability + ShadowBranch core ready"}}"#;
    let cmd_escaped = cmd_json.replace('\\', "\\\\").replace('"', "\\\"");
    let guest_wat = format!(
        r#"
        (module
            (import "os_mcp" "dispatch_action" (func $dispatch (param i32 i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "{cmd_escaped}")
            (func (export "run") (result i32)
                (call $dispatch (i32.const 0) (i32.const {len}))
            )
        )
    "#,
        len = cmd_json.len()
    );
    let session = wasm_backend
        .start(SandboxSpec {
            image: SandboxImage {
                format: ImageFormat::WasmCoreModule,
                bytes: guest_wat.into_bytes(),
            },
            agent_id: "wasm-draft-helper".to_string(),
            token: sub_token,
            initial_branch: None,
            limits: SandboxLimits { cpu_budget: 50_000 },
            entry: "run".to_string(),
            vfs: None,
            network: None,
        })
        .await?;
    let report = session.run().await?;
    let branch_id = report
        .active_branch
        .expect("Wasm guest created ShadowBranch");
    println!(
        "[3] Wasm guest isolated action in ShadowBranch {:?} (tier={}, cpu_consumed={}/{})",
        branch_id.0, report.tier, report.cpu_consumed, report.cpu_budget
    );
    println!(
        "    Main release_note is still untouched: {:?}",
        store.snapshot().main_state.release_note
    );

    // 5. 人間が並行して Main に別タスクを追加 -> 自動リベース（Auto-Rebase）が発動
    store
        .dispatch_human(
            APPROVER,
            WorkspaceAction::AddTask {
                id: "T-2".to_string(),
                title: "Audit Wasm fuel limit".to_string(),
                priority: 2,
            },
        )
        .await?;
    println!(
        "[4] Human updated Main concurrently -> ShadowBranch auto-rebased to Rev {:?}",
        store.snapshot().revision
    );

    // 6. 親エージェントが同一ブランチ上で Irreversible 操作を実行 -> 承認ゲート起動
    let outcome = store
        .dispatch_agent(
            "agent-release-bot",
            root_token.clone(),
            Some(branch_id),
            WorkspaceAction::PublishRelease {
                version: "v1.0.0".to_string(),
                target_endpoint: "https://release.penumbra.local".to_string(),
            },
        )
        .await?;
    if let DispatchOutcome::AwaitingApproval {
        effect_id,
        risk_score,
        risk_factors,
        summary,
        ..
    } = outcome
    {
        println!(
            "[5] Irreversible action frozen at Secure Chrome Gate: effect={:?}, risk={risk_score} ({} factors), summary={summary}",
            effect_id.map(|id| id.0),
            risk_factors.len()
        );
    }

    // Dual Projection の確認：Layer 2 (Secure Chrome) が ViewNodeIR の最後尾へ強制挿入される
    let view = store.read_view().project_view();
    let top_layer = view.children.last().map(|n| (n.layer_tag, n.id.as_str()));
    println!("[6] Dual Projection ViewNodeIR top layer = {top_layer:?}");

    // 7. 署名なしの承認は拒否される（不可逆操作には承認者のデバイス署名が必須、ADR-0041）
    let unsigned = store.approve_branch(APPROVER, branch_id, None).await;
    println!("[7] Approval without a device signature is refused: {unsigned:?}");

    // 人間が Secure Chrome で承認し、署名デバイスで challenge に署名 -> O(1) 原子的コミット & 非同期 Effect 実行
    if let Some(signer) = &signer {
        store
            .approve_branch_with_signer(APPROVER, branch_id, None, signer.as_ref())
            .await?;
        println!(
            "    Human approved with device {} -> committed atomically, waiting for async Effect...",
            signer.device_id()
        );

        // 非同期 Effect 完了イベントを待機
        loop {
            if let Ok(StoreEvent::EffectCompleted {
                effect_id,
                new_revision,
            }) = events.recv().await
            {
                println!(
                    "[8] Async Effect {:?} completed -> Main updated to Rev {}",
                    effect_id.0, new_revision.0
                );
                break;
            }
        }

        let final_snap = store.snapshot();
        println!(
            "    Published releases in Main: {:?}",
            final_snap.main_state.published_releases
        );
    } else {
        println!(
            "[8] Skipped: no approval signing device (run with --dev-attestation to sign with a development key)"
        );
    }

    // 8. 無限ループ Wasm 攻撃の Fuel 遮断実証
    let dos_wat = r#"
        (module
            (memory (export "memory") 1)
            (func (export "run") (result i32)
                (loop $inf (br $inf))
                (i32.const 0)
            )
        )
    "#;
    let dos_session = wasm_backend
        .start(SandboxSpec {
            image: SandboxImage {
                format: ImageFormat::WasmCoreModule,
                bytes: dos_wat.as_bytes().to_vec(),
            },
            agent_id: "agent-release-bot".to_string(),
            token: root_token,
            initial_branch: None,
            limits: SandboxLimits { cpu_budget: 10_000 },
            entry: "run".to_string(),
            vfs: None,
            network: None,
        })
        .await?;
    let dos_res = dos_session.run().await;
    match dos_res {
        Err(SandboxError::OutOfCpuBudget { limit }) => {
            println!(
                "[9] Infinite-loop Wasm DoS blocked deterministically (OutOfCpuBudget at limit={limit})"
            );
        }
        other => println!("[9] Unexpected result: {other:?}"),
    }

    // アクティブツール一覧の確認
    let readonly_token = authority.mint(
        "observer",
        BTreeSet::from(["*".to_string()]),
        "/workspace",
        SideEffectLevel::ReadOnly,
        u64::MAX,
        0,
    );
    let visible_tools: Vec<String> = store
        .read_view()
        .active_mcp_tools(&readonly_token, None)
        .into_iter()
        .map(|t| t.name)
        .collect();
    println!("[10] Dynamic MCP tool filtering for ReadOnly capability: {visible_tools:?}");

    store.shutdown().await;
    let _ = loop_handle.await;
    println!("=== Penumbra Core Demo Finished Cleanly ===");
    Ok(())
}
