//! PID 1 が使うカーネル操作（ADR-0046 / ADR-0047）。
//!
//! 疑似ファイルシステムのマウントと電源オフは Linux 固有のシステムコールなので、
//! プラットフォーム境界（ADR-0047）の内側であるこの HAL に置く。`penumbrad` は
//! 「いつマウントし、いつ電源を切るか」だけを決める。

use std::fmt;

/// カーネル操作の失敗。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootError(String);

impl fmt::Display for BootError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BootError {}

/// `/proc`・`/sys`・`/dev` をマウントする。既にマウント済みのものは飛ばす。
///
/// # Errors
/// マウントに失敗した場合、または Linux 以外の場合。
#[cfg(target_os = "linux")]
pub fn mount_pseudo_filesystems() -> Result<(), BootError> {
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
            Err(e) => return Err(BootError(format!("cannot mount {fs} on {target}: {e}"))),
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn mount_pseudo_filesystems() -> Result<(), BootError> {
    Err(BootError("PID 1 boot is only supported on Linux".into()))
}

/// ファイルシステムを同期して電源を切る。成功すれば戻らない。
///
/// # Errors
/// 電源オフが拒否された場合（権限不足・seccomp など）、または Linux 以外の場合。
#[cfg(target_os = "linux")]
pub fn power_off() -> Result<(), BootError> {
    use rustix::system::{RebootCommand, reboot};
    rustix::fs::sync();
    reboot(RebootCommand::PowerOff).map_err(|e| BootError(format!("power off failed: {e}")))
}

#[cfg(not(target_os = "linux"))]
pub fn power_off() -> Result<(), BootError> {
    Err(BootError("PID 1 boot is only supported on Linux".into()))
}
