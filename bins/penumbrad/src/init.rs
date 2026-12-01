//! PID 1（init）としての起動と終了（ADR-0046）。
//!
//! 最小の initramfs では `penumbrad` 自身が `/init` として起動する。PID 1 は
//! 1. 封鎖（ADR-0040）より前に `/proc`・`/sys`・`/dev` をマウントし（封鎖は `mount` を拒否し、
//!    スレッド数の確認に `/proc` が要る）、
//! 2. 処理が終わっても失敗しても**終了せず**電源を切る（PID 1 が終了するとカーネルパニックになる）。
//!
//! カーネル操作そのものはプラットフォーム境界の内側（`penumbra_hal::boot`、ADR-0047）にあり、
//! ここでは「いつ・どの順に行うか」だけを決める。電源オフは seccomp の拒否リストで禁止されているため、
//! PID 1 のときだけ `LockdownPolicy::with_power_off` で電源オフに限って許可する。

use penumbra_hal::boot;

/// このプロセスが PID 1 か。
#[must_use]
pub(crate) fn is_pid1() -> bool {
    cfg!(target_os = "linux") && std::process::id() == 1
}

/// 疑似ファイルシステムをマウントする。
///
/// # Errors
/// マウントに失敗した場合。
pub(crate) fn prepare() -> Result<(), boot::BootError> {
    boot::mount_pseudo_filesystems()
}

/// 電源を切る。戻らない（失敗しても PID 1 は終了できないので待ち続ける）。
pub(crate) fn power_off() -> ! {
    if let Err(e) = boot::power_off() {
        eprintln!("penumbrad (PID 1): {e}");
    }
    loop {
        std::thread::park();
    }
}

/// 起動を続けられない失敗。通常のプロセスなら終了コード 2 で終わり、
/// PID 1 なら理由を表示して電源を切る。
pub(crate) fn fatal(message: impl std::fmt::Display) -> ! {
    eprintln!("penumbrad: {message}");
    if is_pid1() {
        power_off();
    }
    std::process::exit(2);
}
