//! `penumbrad` プロセス自身のホストシステムコール封鎖（ADR-0040）。
//!
//! - **Landlock**: `LockdownPolicy` で許可したパス以外へのファイルシステムアクセスを全面禁止する。
//!   ヘッドレスのランタイム（ストア・MCP・Wasm・承認コンソール）は起動後にファイルを使わないため、
//!   既定では許可パスなし（＝ファイルアクセス全面禁止）で適用する。
//! - **seccomp-bpf**: 権限昇格・サンドボックス脱出・カーネル改変に使われるシステムコールを
//!   拒否リストで `EPERM` にする。許可リスト方式は PID 1 化（Milestone 3 のイメージ生成）で導入する。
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
    pub landlock: LandlockState,
    pub seccomp: SeccompState,
}

impl LockdownReport {
    /// Landlock と seccomp の両方が完全に適用されていれば `true`。
    #[must_use]
    pub fn is_fully_enforced(&self) -> bool {
        self.landlock == LandlockState::FullyEnforced && self.seccomp == SeccompState::Enforced
    }
}

impl fmt::Display for LockdownReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "mode={}, landlock={:?}, seccomp={:?}",
            self.mode, self.landlock, self.seccomp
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
            seccomp: SeccompState::Disabled,
        });
    }

    let report = apply_platform(policy)?;
    if policy.mode == LockdownMode::Strict && !strict_satisfied(report) {
        return Err(LockdownError::StrictUnsatisfied(report));
    }
    Ok(report)
}

/// `Strict` の合格条件。Landlock は ABI v3 のファイルシステム制御を必須要件として
/// 要求するため、`PartiallyEnforced`（v4 以降の追加制御が未対応）も合格とする。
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
        seccomp: SeccompState::Unsupported,
    })
}
