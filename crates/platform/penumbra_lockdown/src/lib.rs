//! `penumbrad` プロセス自身のホストシステムコール封鎖（ADR-0040）。
//!
//! - **Landlock**: `LockdownPolicy` で許可したパス以外へのファイルシステムアクセスを全面禁止する。
//!   ヘッドレスのランタイム（ストア・MCP・Wasm・承認コンソール）は起動後にファイルを使わないため、
//!   既定では許可パスなし（＝ファイルアクセス全面禁止）で適用する。
//! - **Landlock（ネットワーク、ABI v4 / Linux 6.7 以降）**: `LockdownPolicy` で許可したポート以外への
//!   TCP の bind と connect を禁止する（ADR-0084）。UDP（QUIC）は Landlock の対象外。
//!   ファイルシステムとは別のルールセットで適用し、結果を `LockdownReport::landlock_net` で報告する。
//! - **seccomp-bpf**: 権限昇格・サンドボックス脱出・カーネル改変に使われるシステムコールを
//!   拒否リストで `EPERM` にする。PID 1 イメージでは、それに加えて許可リスト（そのイメージで採取した
//!   システムコールだけを通し、ほかは `ENOSYS`）を重ねる（`LockdownPolicy::syscall_allowlist`、ADR-0085）。
//!
//! 封鎖はプロセス単位で取り消せない。**スレッドを生成する前**（tokio ランタイム構築前）に
//! `apply` を呼ぶこと。複数スレッドが存在する場合は `LockdownError::MultiThreaded` を返す。
//!
//! Linux 以外では何もせず、`LockdownReport` で `Unsupported` を報告する（`Strict` ではエラー）。

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod seccomp;

/// 封鎖の強さ。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LockdownMode {
    /// 何も適用しない（`--no-lockdown`）。
    Off,
    /// カーネルが対応する範囲で適用し、未対応の機能は `LockdownReport` で報告する（既定）。
    #[default]
    BestEffort,
    /// Landlock（ABI v3 相当のファイルシステム制御）と seccomp の両方を必須とする。
    /// どちらかを適用できなければ `LockdownError::StrictUnsatisfied` を返す。
    Strict,
}

impl LockdownMode {
    /// CLI 表記（`off` / `best-effort` / `strict`）。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::BestEffort => "best-effort",
            Self::Strict => "strict",
        }
    }
}

impl fmt::Display for LockdownMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for LockdownMode {
    type Err = LockdownError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "off" => Ok(Self::Off),
            "best-effort" => Ok(Self::BestEffort),
            "strict" => Ok(Self::Strict),
            other => Err(LockdownError::InvalidMode(other.to_string())),
        }
    }
}

/// 封鎖ポリシー。
///
/// パスを列挙しない既定値は「ファイルシステムアクセス全面禁止」を意味する。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LockdownPolicy {
    pub mode: LockdownMode,
    /// 読み取り（ファイル読み取り・ディレクトリ列挙）のみ許可するパス。
    pub read_only_paths: Vec<PathBuf>,
    /// 読み書き（作成・削除・切り詰めを含む）を許可するパス。実行は許可しない。
    pub read_write_paths: Vec<PathBuf>,
    /// TCP で bind してよいポート（Landlock ABI v4）。空なら TCP の bind はすべて拒否する。
    /// `0` を入れると、カーネルが選ぶ一時ポートへの bind を許す。
    pub tcp_bind_ports: Vec<u16>,
    /// TCP で connect してよい宛先ポート（Landlock ABI v4）。空なら TCP の connect はすべて拒否する。
    pub tcp_connect_ports: Vec<u16>,
    /// 電源オフ（`reboot(LINUX_REBOOT_CMD_POWER_OFF)`）だけを許す。PID 1 として動き、
    /// 処理の終わりにマシンを止める必要があるときに使う（ADR-0046）。再起動や kexec は拒否のまま。
    pub allow_power_off: bool,
    /// 拒否リストに加えて、PID 1 イメージで採取したシステムコールの許可リストを適用する（`x86_64` のみ、
    /// ADR-0085）。一覧にないシステムコールは `ENOSYS` になる。libc・カーネル・依存クレートが固定された
    /// PID 1 イメージ専用で、開発機では使わない（ADR-0040）。
    pub syscall_allowlist: bool,
}

impl LockdownPolicy {
    /// 許可パスなし（ファイルシステムアクセス全面禁止）のポリシー。
    #[must_use]
    pub fn deny_all_filesystem(mode: LockdownMode) -> Self {
        Self {
            mode,
            ..Self::default()
        }
    }

    /// TCP の bind を `port` に限って許可したポリシーを返す（`0` は一時ポート）。
    #[must_use]
    pub fn with_tcp_bind(mut self, port: u16) -> Self {
        self.tcp_bind_ports.push(port);
        self
    }

    /// TCP の connect を宛先ポート `port` に限って許可したポリシーを返す。
    #[must_use]
    pub fn with_tcp_connect(mut self, port: u16) -> Self {
        self.tcp_connect_ports.push(port);
        self
    }

    /// 電源オフを許可したポリシーを返す（PID 1 用、ADR-0046）。
    #[must_use]
    pub fn with_power_off(mut self) -> Self {
        self.allow_power_off = true;
        self
    }

    /// システムコールの許可リストを適用したポリシーを返す（PID 1 用、ADR-0085）。
    #[must_use]
    pub fn with_syscall_allowlist(mut self) -> Self {
        self.syscall_allowlist = true;
        self
    }

    /// DRM/KMS 全画面モード（ADR-0042）のポリシー（ADR-0043）。
    ///
    /// 表示デバイスと入力デバイス（DRM カード・evdev、ADR-0056）は封鎖の**前に**開いておき、
    /// GPU ドライバ（Vulkan ローダーと ICD）は封鎖の**後に**読み込む前提で、次だけを許可する。
    /// 存在しないパスは無視されるため、配布ごとの差異はそのまま吸収される。
    ///
    /// - 読み書き: `/dev/dri`（GPU のレンダーノード）、`/dev/input`（入力デバイスのホットプラグ）
    /// - 読み取り: 共有ライブラリ（ドライバの `dlopen`）、Vulkan の ICD / レイヤー定義、
    ///   Mesa の drirc、`/sys`（GPU・入力デバイスの情報）、`/run/udev`（GPU ドライバが参照する udev DB）
    ///
    /// `/etc` は動的リンカのキャッシュと Vulkan / Mesa の設定だけを許可し、それ以外
    /// （`/etc/shadow` など）とホームディレクトリは読めない。
    #[must_use]
    pub fn display_session(mode: LockdownMode) -> Self {
        let paths = |list: &[&str]| list.iter().map(PathBuf::from).collect();
        Self {
            mode,
            read_only_paths: paths(&[
                "/usr/lib",
                "/usr/lib64",
                "/usr/lib32",
                "/lib",
                "/lib64",
                "/usr/local/lib",
                "/etc/ld.so.cache",
                "/usr/share/vulkan",
                "/usr/local/share/vulkan",
                "/etc/vulkan",
                "/usr/share/drirc.d",
                "/etc/drirc",
                "/usr/share/glvnd",
                "/etc/glvnd",
                "/sys",
                "/run/udev",
            ]),
            read_write_paths: paths(&["/dev/dri", "/dev/input"]),
            tcp_bind_ports: Vec::new(),
            tcp_connect_ports: Vec::new(),
            allow_power_off: false,
            syscall_allowlist: false,
        }
    }
}

/// Landlock の適用結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LandlockState {
    /// `LockdownMode::Off` のため適用しなかった。
    Disabled,
    /// Linux 以外のため適用できない。
    Unsupported,
    /// カーネルが Landlock に対応していない（または無効化されている）。
    NotEnforced,
    /// 一部の制御のみ適用された（古いカーネル）。
    PartiallyEnforced,
    /// 要求したすべての制御が適用された。
    FullyEnforced,
}

/// seccomp-bpf の適用結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeccompState {
    /// `LockdownMode::Off` のため適用しなかった。
    Disabled,
    /// Linux 以外、または拒否リストを持たない CPU アーキテクチャ（`x86_64` / `aarch64` 以外）のため適用できない。
    Unsupported,
    /// 拒否リストを全スレッドへ適用した。
    Enforced,
}

/// `apply` の結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockdownReport {
    pub mode: LockdownMode,
    /// ファイルシステムの Landlock ルールセット。
    pub landlock: LandlockState,
    /// ネットワーク（TCP の bind / connect）の Landlock ルールセット。ABI v4 未満のカーネルでは
    /// `NotEnforced`。
    pub landlock_net: LandlockState,
    pub seccomp: SeccompState,
    /// seccomp の許可リスト（ADR-0085）を適用したか。
    pub seccomp_allowlist: bool,
}

impl LockdownReport {
    /// Landlock（ファイルシステムとネットワーク）と seccomp がすべて完全に適用されていれば `true`。
    #[must_use]
    pub fn is_fully_enforced(&self) -> bool {
        self.landlock == LandlockState::FullyEnforced
            && self.landlock_net == LandlockState::FullyEnforced
            && self.seccomp == SeccompState::Enforced
    }
}

impl fmt::Display for LockdownReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "mode={}, landlock={:?}, landlock_net={:?}, seccomp={:?}, seccomp_allowlist={}",
            self.mode, self.landlock, self.landlock_net, self.seccomp, self.seccomp_allowlist
        )
    }
}

/// 封鎖の失敗。
#[derive(Debug, thiserror::Error)]
pub enum LockdownError {
    #[error("unknown lockdown mode '{0}' (expected off, best-effort or strict)")]
    InvalidMode(String),
    #[error("lockdown must be applied before other threads start ({threads} threads are running)")]
    MultiThreaded { threads: usize },
    #[error("failed to apply the Landlock ruleset: {0}")]
    Landlock(String),
    #[error("failed to apply the seccomp filter: {0}")]
    Seccomp(String),
    #[error("strict lockdown could not be fully applied ({0})")]
    StrictUnsatisfied(LockdownReport),
}

/// 呼び出し元プロセスへ封鎖を適用する。取り消しはできない。
///
/// # Errors
/// - 他のスレッドが既に存在する場合（`MultiThreaded`）。
/// - Landlock / seccomp の適用自体が失敗した場合。
/// - `Strict` で必須の制御を適用できなかった場合（`StrictUnsatisfied`）。
pub fn apply(policy: &LockdownPolicy) -> Result<LockdownReport, LockdownError> {
    if policy.mode == LockdownMode::Off {
        return Ok(LockdownReport {
            mode: LockdownMode::Off,
            landlock: LandlockState::Disabled,
            landlock_net: LandlockState::Disabled,
            seccomp: SeccompState::Disabled,
            seccomp_allowlist: false,
        });
    }

    let report = apply_platform(policy)?;
    if policy.mode == LockdownMode::Strict
        && (!strict_satisfied(report) || policy.syscall_allowlist && !report.seccomp_allowlist)
    {
        return Err(LockdownError::StrictUnsatisfied(report));
    }
    Ok(report)
}

/// `Strict` の合格条件。Landlock は ABI v3 のファイルシステム制御を必須要件として
/// 要求するため、`PartiallyEnforced`（v4 以降の追加制御が未対応）も合格とする。
/// ネットワークの制限（ABI v4、Linux 6.7 以降）は必須にしない（ADR-0084）。
fn strict_satisfied(report: LockdownReport) -> bool {
    matches!(
        report.landlock,
        LandlockState::FullyEnforced | LandlockState::PartiallyEnforced
    ) && report.seccomp == SeccompState::Enforced
}

#[cfg(target_os = "linux")]
fn apply_platform(policy: &LockdownPolicy) -> Result<LockdownReport, LockdownError> {
    linux::apply(policy)
}

#[cfg(not(target_os = "linux"))]
#[allow(clippy::unnecessary_wraps)]
fn apply_platform(policy: &LockdownPolicy) -> Result<LockdownReport, LockdownError> {
    Ok(LockdownReport {
        mode: policy.mode,
        landlock: LandlockState::Unsupported,
        landlock_net: LandlockState::Unsupported,
        seccomp: SeccompState::Unsupported,
        seccomp_allowlist: false,
    })
}
