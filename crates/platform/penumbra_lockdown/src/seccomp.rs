//! seccomp-bpf 拒否リスト（ADR-0040）。
//!
//! 既定動作は許可（`Allow`）とし、権限昇格・サンドボックス脱出・カーネル改変・
//! 他プロセスへの干渉に使われるシステムコールだけを `EPERM` で拒否する。
//! ヘッドレスのランタイムはこれらを一切使わない。
//!
//! PID 1 イメージでは、その上に許可リスト（`allowlist`、ADR-0085）を重ねる。一覧は、イメージと同じ
//! musl の静的バイナリでブートデモを `strace -f` し、封鎖後に呼ばれたシステムコールを採取したもの。
//! 一覧にないシステムコールは `ENOSYS`（libc が古い呼び出しへフォールバックできる）。引数の検査
//! （`clone` のフラグ・`socket` のファミリ・`ioctl`・`reboot` のコマンド）は拒否リストが引き続き行う。

use crate::{LockdownError, SeccompState};

/// 拒否リストを適用し、`allowlist` なら許可リストも重ねる。戻り値の `bool` は許可リストを適用したか。
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(crate) fn apply(
    allow_power_off: bool,
    allowlist: bool,
) -> Result<(SeccompState, bool), LockdownError> {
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

    // 許可リスト：一致したら許可、それ以外は ENOSYS（x86_64 のみ。採取したのがそのアーキテクチャ）
    let allowed = match (allowlist, rules::allowlist().map_err(|e| err(&e))?) {
        (true, Some(rules)) => Some(
            SeccompFilter::new(
                rules,
                SeccompAction::Errno(errno(libc::ENOSYS)),
                SeccompAction::Allow,
                arch,
            )
            .and_then(TryInto::<BpfProgram>::try_into)
            .map_err(|e| err(&e))?,
        ),
        _ => None,
    };

    // TSYNC で全スレッドへ適用する（apply 時点で単一スレッドであることは確認済み）。
    // 許可リストは `seccomp` 自体を許さないので最後に入れる。同じ ERRNO が複数のフィルタから返るときは
    // 後に入れたものが優先されるため、拒否リストにあって許可リストにないものは ENOSYS になる。
    // 許可リストにあって拒否リストが引数で拒否するもの（`clone` の名前空間フラグ・`reboot` の
    // 電源オフ以外）は、ALLOW より ERRNO が強いので EPERM のまま。
    seccompiler::apply_filter_all_threads(&clone3).map_err(|e| err(&e))?;
    seccompiler::apply_filter_all_threads(&denylist).map_err(|e| err(&e))?;
    if let Some(allowed) = &allowed {
        seccompiler::apply_filter_all_threads(allowed).map_err(|e| err(&e))?;
    }
    Ok((SeccompState::Enforced, allowed.is_some()))
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
#[allow(clippy::unnecessary_wraps)]
pub(crate) fn apply(
    _allow_power_off: bool,
    _allowlist: bool,
) -> Result<(SeccompState, bool), LockdownError> {
    Ok((SeccompState::Unsupported, false))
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

    /// PID 1 イメージの許可リスト（x86_64、ADR-0085）。
    ///
    /// イメージと同じ musl 静的バイナリ（`nix build .#penumbrad`）のブートデモを `strace -f` で 3 回
    /// 実行し、seccomp の適用後に呼ばれたものを採取した。採取した一覧を変えるときは同じ手順で
    /// 取り直し、`nix build .#checks.x86_64-linux.boot` で確かめる。
    #[cfg(target_arch = "x86_64")]
    const ALLOWED: &[libc::c_long] = &[
        // ── 採取したもの ──
        // メモリ（アロケータ・スタック・Wasmtime の線形メモリ）
        libc::SYS_brk,
        libc::SYS_mmap,
        libc::SYS_mprotect,
        libc::SYS_munmap,
        libc::SYS_memfd_create,
        // スレッドと同期（tokio のワーカー。`clone` は `CLONE_THREAD` 付きだけを許す。下の `allowlist`）
        libc::SYS_futex,
        libc::SYS_gettid,
        libc::SYS_prctl,
        libc::SYS_sched_getaffinity,
        libc::SYS_sched_yield,
        libc::SYS_exit,
        libc::SYS_exit_group,
        // シグナル（スタックオーバーフロー検出の代替スタック）
        libc::SYS_rt_sigaction,
        libc::SYS_rt_sigprocmask,
        libc::SYS_sigaltstack,
        // イベントループ
        libc::SYS_epoll_create1,
        libc::SYS_epoll_ctl,
        libc::SYS_epoll_pwait,
        libc::SYS_eventfd2,
        // ファイルディスクリプタ（開く可否は Landlock が決める。ここで ENOSYS にすると
        // 標準ライブラリの EACCES 前提の処理と食い違う）
        libc::SYS_open,
        libc::SYS_close,
        libc::SYS_fcntl,
        libc::SYS_write,
        // 乱数（注入されたエントロピー、ADR-0048）
        libc::SYS_getrandom,
        // ── PID 1 の終わり（電源オフ、ADR-0046。コマンドは拒否リストが検査する） ──
        libc::SYS_sync,
        libc::SYS_reboot,
        // ── 採取した環境では呼ばれなかったが、同じコードが別の環境で呼ぶもの ──
        // vDSO が使えないクロックソース（QEMU の TCG など）での時刻取得と待機
        libc::SYS_clock_gettime,
        libc::SYS_clock_nanosleep,
        libc::SYS_nanosleep,
        // musl の malloc が大きな領域を伸縮・返却するとき
        libc::SYS_mremap,
        libc::SYS_madvise,
        // `open` の代わりに `openat` を使う libc、eventfd の読み出し、シグナルハンドラからの復帰
        libc::SYS_openat,
        libc::SYS_read,
        libc::SYS_rt_sigreturn,
        // パニック時の abort（自分自身への SIGABRT）
        libc::SYS_getpid,
        libc::SYS_tgkill,
        // glibc のスレッド開始（rseq の登録に失敗すると glibc は異常終了する）と、エラー表示の writev。
        // イメージは musl だが、許可リストを libc に依存させない
        libc::SYS_rseq,
        libc::SYS_set_robust_list,
        libc::SYS_writev,
    ];

    /// aarch64 では採取していないので、許可リストはない。
    #[cfg(not(target_arch = "x86_64"))]
    const ALLOWED: &[libc::c_long] = &[];

    /// 許可リストのルール集合。採取していないアーキテクチャでは `None`。
    ///
    /// 一覧のものは無条件に許可し、`clone` は `CLONE_THREAD` 付き（スレッドの作成）だけを許可する。
    /// PID 1 のランタイムは子プロセスを作らないので、fork 相当の `clone` は ENOSYS になる。
    pub(super) fn allowlist() -> Result<Option<Rules>, BackendError> {
        if ALLOWED.is_empty() {
            return Ok(None);
        }
        let mut rules: Rules = ALLOWED.iter().map(|&nr| (nr, Vec::new())).collect();
        let thread = to_u64(libc::CLONE_THREAD);
        rules.insert(
            libc::SYS_clone,
            vec![SeccompRule::new(vec![cond(
                0,
                SeccompCmpArgLen::Qword,
                SeccompCmpOp::MaskedEq(thread),
                thread,
            )?])?],
        );
        Ok(Some(rules))
    }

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
