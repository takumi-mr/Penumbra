//! seccomp-bpf 拒否リスト（ADR-0040）。
//!
//! 既定動作は許可（`Allow`）とし、権限昇格・サンドボックス脱出・カーネル改変・
//! 他プロセスへの干渉に使われるシステムコールだけを `EPERM` で拒否する。
//! ヘッドレスのランタイムはこれらを一切使わない。許可リスト方式は PID 1 化の段階で導入する。

use crate::{LockdownError, SeccompState};

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(crate) fn apply(allow_power_off: bool) -> Result<SeccompState, LockdownError> {
    use rules::Rules;
    use seccompiler::{BpfProgram, SeccompAction, SeccompFilter, TargetArch};

    let arch = TargetArch::try_from(std::env::consts::ARCH)
        .map_err(|e| LockdownError::Seccomp(e.to_string()))?;
    let err = |e: &dyn std::fmt::Display| LockdownError::Seccomp(e.to_string());
    let build = |rules: Rules, action| -> Result<BpfProgram, LockdownError> {
        SeccompFilter::new(rules, SeccompAction::Allow, action, arch)
            .and_then(TryInto::try_into)
            .map_err(|e| err(&e))
    };

    // clone3 は引数が構造体ポインタで名前空間フラグを検査できないため ENOSYS を返し、
    // libc を（フラグを検査できる）clone へフォールバックさせる。
    let clone3 = build(
        std::iter::once((libc::SYS_clone3, Vec::new())).collect(),
        SeccompAction::Errno(errno(libc::ENOSYS)),
    )?;
    let denylist = build(
        rules::denylist(allow_power_off).map_err(|e| err(&e))?,
        SeccompAction::Errno(errno(libc::EPERM)),
    )?;

    // TSYNC で全スレッドへ適用する（apply 時点で単一スレッドであることは確認済み）。
    seccompiler::apply_filter_all_threads(&clone3).map_err(|e| err(&e))?;
    seccompiler::apply_filter_all_threads(&denylist).map_err(|e| err(&e))?;
    Ok(SeccompState::Enforced)
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
#[allow(clippy::unnecessary_wraps)]
pub(crate) fn apply(_allow_power_off: bool) -> Result<SeccompState, LockdownError> {
    Ok(SeccompState::Unsupported)
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn errno(code: libc::c_int) -> u32 {
    u32::try_from(code).expect("errno constants are positive")
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod rules {
    use seccompiler::{
        BackendError, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompRule,
    };
    use std::collections::BTreeMap;

    /// システムコール番号 → 一致条件（空なら無条件一致）。
    pub(super) type Rules = BTreeMap<i64, Vec<SeccompRule>>;

    /// 無条件で拒否するシステムコール。
    const ALWAYS_DENIED: &[libc::c_long] = &[
        // 他プロセスのメモリ・ファイルディスクリプタへの干渉
        libc::SYS_ptrace,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_pidfd_getfd,
        // 任意コード実行（ランタイムは exec しない。Landlock の Execute 拒否と二重化）
        libc::SYS_execve,
        libc::SYS_execveat,
        // 名前空間・マウント操作（コンテナ脱出の足場）
        libc::SYS_unshare,
        libc::SYS_setns,
        libc::SYS_mount,
        libc::SYS_umount2,
        libc::SYS_pivot_root,
        libc::SYS_chroot,
        libc::SYS_open_tree,
        libc::SYS_move_mount,
        libc::SYS_fsopen,
        libc::SYS_fsconfig,
        libc::SYS_fsmount,
        libc::SYS_fspick,
        libc::SYS_mount_setattr,
        libc::SYS_name_to_handle_at,
        libc::SYS_open_by_handle_at,
        // カーネル改変・カーネル攻撃面
        libc::SYS_init_module,
        libc::SYS_finit_module,
        libc::SYS_delete_module,
        libc::SYS_kexec_load,
        libc::SYS_kexec_file_load,
        libc::SYS_bpf,
        libc::SYS_perf_event_open,
        libc::SYS_userfaultfd,
        libc::SYS_io_uring_setup,
        libc::SYS_io_uring_enter,
        libc::SYS_io_uring_register,
        libc::SYS_keyctl,
        libc::SYS_add_key,
        libc::SYS_request_key,
        libc::SYS_personality,
        // システム全体の設定変更
        libc::SYS_swapon,
        libc::SYS_swapoff,
        libc::SYS_syslog,
        libc::SYS_acct,
        libc::SYS_settimeofday,
        libc::SYS_clock_settime,
        libc::SYS_clock_adjtime,
        libc::SYS_adjtimex,
        libc::SYS_sethostname,
        libc::SYS_setdomainname,
        libc::SYS_quotactl,
        libc::SYS_vhangup,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_iopl,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_ioperm,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_uselib,
    ];

    /// 新しい名前空間を作る `clone` フラグ。
    const NAMESPACE_CLONE_FLAGS: &[libc::c_int] = &[
        libc::CLONE_NEWNS,
        libc::CLONE_NEWCGROUP,
        libc::CLONE_NEWUTS,
        libc::CLONE_NEWIPC,
        libc::CLONE_NEWUSER,
        libc::CLONE_NEWPID,
        libc::CLONE_NEWNET,
    ];

    /// ランタイムが使うソケットのアドレスファミリ（これ以外は拒否）。
    const ALLOWED_SOCKET_FAMILIES: &[libc::c_int] = &[libc::AF_UNIX, libc::AF_INET, libc::AF_INET6];

    /// 端末への入力注入に使われる ioctl。
    const DENIED_IOCTLS: &[libc::Ioctl] = &[libc::TIOCSTI, libc::TIOCLINUX];

    fn cond(
        arg: u8,
        len: SeccompCmpArgLen,
        op: SeccompCmpOp,
        value: u64,
    ) -> Result<SeccompCondition, BackendError> {
        SeccompCondition::new(arg, len, op, value)
    }

    fn to_u64(value: libc::c_int) -> u64 {
        u64::try_from(value).expect("flag and address family constants are non-negative")
    }

    /// 拒否リストのルール集合を組み立てる。一致したシステムコールは `EPERM` になる。
    ///
    /// `reboot` は既定で拒否する。`allow_power_off`（PID 1 として動くとき、ADR-0046）なら
    /// 電源オフ（`LINUX_REBOOT_CMD_POWER_OFF`）だけを許し、再起動・kexec などは拒否する。
    pub(super) fn denylist(allow_power_off: bool) -> Result<Rules, BackendError> {
        let mut rules: Rules = ALWAYS_DENIED.iter().map(|&nr| (nr, Vec::new())).collect();

        // clone: 名前空間フラグのいずれかが立っていれば拒否（ルール同士は OR）。
        let clone_rules = NAMESPACE_CLONE_FLAGS
            .iter()
            .map(|&flag| {
                let flag = to_u64(flag);
                SeccompRule::new(vec![cond(
                    0,
                    SeccompCmpArgLen::Qword,
                    SeccompCmpOp::MaskedEq(flag),
                    flag,
                )?])
            })
            .collect::<Result<_, _>>()?;
        rules.insert(libc::SYS_clone, clone_rules);

        // socket: 許可ファミリのどれとも一致しなければ拒否（条件同士は AND）。
        let socket_rule = SeccompRule::new(
            ALLOWED_SOCKET_FAMILIES
                .iter()
                .map(|&family| cond(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, to_u64(family)))
                .collect::<Result<_, _>>()?,
        )?;
        rules.insert(libc::SYS_socket, vec![socket_rule]);

        // ioctl: 端末入力注入を拒否。
        let ioctl_rules = DENIED_IOCTLS
            .iter()
            .map(|&request| {
                // `libc::Ioctl` は glibc では c_ulong、musl では c_int。比較は下位 32 ビット（Dword）
                let request =
                    u32::try_from(request).expect("terminal ioctl request numbers fit in 32 bits");
                SeccompRule::new(vec![cond(
                    1,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::Eq,
                    u64::from(request),
                )?])
            })
            .collect::<Result<_, _>>()?;
        rules.insert(libc::SYS_ioctl, ioctl_rules);

        // reboot(magic1, magic2, cmd, arg): cmd は第 3 引数
        let reboot_rules = if allow_power_off {
            let power_off = u32::from_ne_bytes(libc::LINUX_REBOOT_CMD_POWER_OFF.to_ne_bytes());
            vec![SeccompRule::new(vec![cond(
                2,
                SeccompCmpArgLen::Dword,
                SeccompCmpOp::Ne,
                u64::from(power_off),
            )?])?]
        } else {
            Vec::new()
        };
        rules.insert(libc::SYS_reboot, reboot_rules);

        Ok(rules)
    }
}
