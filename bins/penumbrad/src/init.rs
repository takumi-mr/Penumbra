//! PID 1（init）としての起動と終了（ADR-0046）。
//!
//! 最小の initramfs では `penumbrad` 自身が `/init` として起動する。PID 1 は
//! 1. 封鎖（ADR-0040）より前に `/proc`・`/sys`・`/dev` をマウントし（封鎖は `mount` を拒否し、
//!    スレッド数の確認に `/proc` が要る）、
//! 2. 処理が終わっても失敗しても**終了せず**電源を切る（PID 1 が終了するとカーネルパニックになる）。
//!
//! 電源オフは seccomp の拒否リストで禁止されているため、PID 1 のときだけ
//! `LockdownPolicy::with_power_off` で電源オフに限って許可する。

/// このプロセスが PID 1 か。
#[must_use]
pub(crate) fn is_pid1() -> bool {
    cfg!(target_os = "linux") && std::process::id() == 1
}

/// 疑似ファイルシステムをマウントする。既にマウント済みなら何もしない。
///
/// # Errors
/// マウントに失敗した場合。
#[cfg(target_os = "linux")]
pub(crate) fn prepare() -> Result<(), String> {
    use rustix::mount::{MountFlags, mount};
    let hardened = MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC;
    let mounts = [
        ("proc", "/proc", "proc", hardened),
        ("sysfs", "/sys", "sysfs", hardened),
        (
            "devtmpfs",
            "/dev",
            "devtmpfs",
            MountFlags::NOSUID | MountFlags::NOEXEC,
        ),
    ];
    for (source, target, fs, flags) in mounts {
        match mount(source, target, fs, flags, None::<&std::ffi::CStr>) {
            Ok(()) | Err(rustix::io::Errno::BUSY) => {}
            Err(e) => return Err(format!("cannot mount {fs} on {target}: {e}")),
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
#[allow(clippy::unnecessary_wraps)]
pub(crate) fn prepare() -> Result<(), String> {
    Ok(())
}

/// ディスクを同期して電源を切る。戻らない。
#[cfg(target_os = "linux")]
pub(crate) fn power_off() -> ! {
    use rustix::system::{RebootCommand, reboot};
    rustix::fs::sync();
    if let Err(e) = reboot(RebootCommand::PowerOff) {
        eprintln!("penumbrad (PID 1): power off failed: {e}");
    }
    // PID 1 は終了できない
    loop {
        std::thread::park();
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn power_off() -> ! {
    unreachable!("penumbrad only runs as PID 1 on Linux")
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
