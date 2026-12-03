//! 封鎖の実効性テスト（ADR-0040）。
//!
//! 封鎖はプロセス単位で取り消せないため、このバイナリは自分自身をシナリオごとに子プロセスとして
//! 再起動し、子の中で `apply` してから許可・拒否の両方を検証する（`harness = false`）。
//! 親プロセス（未封鎖）では、拒否されるはずの操作が本来は成功することを対照として確認する。

fn main() {
    if cfg!(miri) {
        println!("lockdown_enforcement: skipped under Miri (needs real syscalls)");
        return;
    }
    #[cfg(target_os = "linux")]
    linux::main();
    #[cfg(not(target_os = "linux"))]
    println!("lockdown_enforcement: Linux-only scenarios skipped on this platform");
}

#[cfg(target_os = "linux")]
mod linux {
    use penumbra_lockdown::{
        LandlockState, LockdownError, LockdownMode, LockdownPolicy, SeccompState, apply,
    };
    use std::io::ErrorKind;
    use std::net::TcpListener;
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    const SCENARIO_ENV: &str = "PENUMBRA_LOCKDOWN_SCENARIO";
    const DIR_ENV: &str = "PENUMBRA_LOCKDOWN_DIR";

    type Scenario = (&'static str, fn(&Path));

    const SCENARIOS: &[Scenario] = &[
        (
            "deny_all_policy_blocks_filesystem",
            deny_all_policy_blocks_filesystem,
        ),
        ("allowed_paths_follow_policy", allowed_paths_follow_policy),
        (
            "seccomp_denies_exec_and_foreign_sockets",
            seccomp_denies_exec_and_foreign_sockets,
        ),
        (
            "threads_and_allowed_sockets_still_work",
            threads_and_allowed_sockets_still_work,
        ),
        ("strict_mode_is_satisfied", strict_mode_is_satisfied),
        (
            "multithreaded_process_is_rejected",
            multithreaded_process_is_rejected,
        ),
        ("off_mode_applies_nothing", off_mode_applies_nothing),
        (
            "display_session_allows_drivers_but_not_user_data",
            display_session_allows_drivers_but_not_user_data,
        ),
        (
            "syscall_allowlist_runs_the_runtime_and_refuses_the_rest",
            syscall_allowlist_runs_the_runtime_and_refuses_the_rest,
        ),
        ("tcp_follows_the_policy_ports", tcp_follows_the_policy_ports),
    ];

    pub(super) fn main() {
        if let Ok(name) = std::env::var(SCENARIO_ENV) {
            let dir = PathBuf::from(std::env::var(DIR_ENV).expect("scenario dir"));
            let (_, run) = SCENARIOS
                .iter()
                .find(|(n, _)| *n == name)
                .expect("known scenario");
            run(&dir);
            return;
        }

        control_checks();
        let exe = std::env::current_exe().expect("current exe");
        let mut failed = Vec::new();
        for (name, _) in SCENARIOS {
            let dir = fixture_dir(name);
            let out = Command::new(&exe)
                .env(SCENARIO_ENV, name)
                .env(DIR_ENV, &dir)
                .output()
                .expect("spawn scenario");
            let _ = std::fs::remove_dir_all(&dir);
            if out.status.success() {
                println!("test {name} ... ok");
            } else {
                println!("test {name} ... FAILED ({})", out.status);
                println!("{}", String::from_utf8_lossy(&out.stderr));
                failed.push(*name);
            }
        }
        assert!(failed.is_empty(), "failed scenarios: {failed:?}");
        println!("test result: ok. {} passed", SCENARIOS.len());
    }

    /// 未封鎖の親プロセスでは、シナリオで拒否を確認する操作が成功することを確かめる。
    fn control_checks() {
        assert!(
            Command::new("/bin/true").status().expect("exec").success(),
            "exec must work without lockdown"
        );
        netlink_socket().expect("netlink socket must work without lockdown");
        std::fs::read_to_string("/proc/self/status").expect("fs must work without lockdown");
    }

    /// 各シナリオ用に ro/ rw/ outside/ を持つ作業ディレクトリを作る。
    fn fixture_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("penumbra-lockdown-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in ["ro", "rw", "outside"] {
            std::fs::create_dir_all(dir.join(sub)).expect("create fixture dir");
        }
        std::fs::write(dir.join("ro/data.txt"), "read-only").expect("write fixture");
        std::fs::write(dir.join("outside/secret.txt"), "secret").expect("write fixture");
        dir
    }

    fn netlink_socket() -> std::io::Result<()> {
        use rustix::net::{AddressFamily, SocketType, socket};
        socket(AddressFamily::NETLINK, SocketType::DGRAM, None)
            .map(drop)
            .map_err(std::io::Error::from)
    }

    fn assert_denied<T: std::fmt::Debug>(res: std::io::Result<T>, what: &str) {
        let err = res.expect_err(what);
        assert_eq!(err.kind(), ErrorKind::PermissionDenied, "{what}: {err}");
    }

    fn assert_eperm<T: std::fmt::Debug>(res: std::io::Result<T>, what: &str) {
        let err = res.expect_err(what);
        // seccomp は EPERM、Landlock は EACCES を返す。seccomp で止まったことを区別する。
        assert_eq!(
            err.raw_os_error(),
            Some(rustix::io::Errno::PERM.raw_os_error()),
            "{what}: {err}"
        );
    }

    fn apply_ok(policy: &LockdownPolicy) {
        let report = apply(policy).expect("apply lockdown");
        assert!(
            matches!(
                report.landlock,
                LandlockState::FullyEnforced | LandlockState::PartiallyEnforced
            ),
            "Landlock must be enforced on the test kernel: {report}"
        );
        assert_eq!(report.seccomp, SeccompState::Enforced, "{report}");
    }

    /// いま空いているループバックのポート（封鎖前に調べる）。
    fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("probe a free port")
            .port()
    }

    /// Landlock のネットワーク制御（ABI v4）は Linux 6.7 以降。封鎖前に `/proc` から調べる。
    fn kernel_has_landlock_net() -> bool {
        let release =
            std::fs::read_to_string("/proc/sys/kernel/osrelease").expect("kernel release");
        let mut parts = release
            .trim()
            .split(['.', '-'])
            .map(|p| p.parse::<u32>().unwrap_or(0));
        let version = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
        version >= (6, 7)
    }

    // ─── シナリオ ──────────────────────────────────────────────────────────

    fn deny_all_policy_blocks_filesystem(dir: &Path) {
        apply_ok(&LockdownPolicy::deny_all_filesystem(
            LockdownMode::BestEffort,
        ));

        assert_denied(std::fs::read_to_string("/etc/passwd"), "read /etc/passwd");
        assert_denied(std::fs::read_dir("/"), "list /");
        assert_denied(
            std::fs::read_to_string(dir.join("ro/data.txt")),
            "read fixture",
        );
        assert_denied(std::fs::write(dir.join("rw/new.txt"), "x"), "create file");
        // 既に開いている標準出力・標準エラーは使える
        println!("stdout still works");
        eprintln!("stderr still works");
    }

    fn allowed_paths_follow_policy(dir: &Path) {
        apply_ok(&LockdownPolicy {
            mode: LockdownMode::BestEffort,
            read_only_paths: vec![dir.join("ro")],
            read_write_paths: vec![dir.join("rw")],
            ..LockdownPolicy::default()
        });

        // 読み取り専用パス：読めるが書けない
        assert_eq!(
            std::fs::read_to_string(dir.join("ro/data.txt")).expect("read ro"),
            "read-only"
        );
        assert_denied(std::fs::write(dir.join("ro/data.txt"), "x"), "overwrite ro");
        assert_denied(std::fs::write(dir.join("ro/new.txt"), "x"), "create in ro");

        // 読み書きパス：作成・読み取り・削除できる
        let file = dir.join("rw/new.txt");
        std::fs::write(&file, "rw").expect("create in rw");
        assert_eq!(std::fs::read_to_string(&file).expect("read rw"), "rw");
        std::fs::remove_file(&file).expect("remove in rw");

        // 許可外：読めない
        assert_denied(
            std::fs::read_to_string(dir.join("outside/secret.txt")),
            "read outside",
        );
        assert_denied(std::fs::read_to_string("/etc/passwd"), "read /etc/passwd");
    }

    fn seccomp_denies_exec_and_foreign_sockets(_dir: &Path) {
        apply_ok(&LockdownPolicy::deny_all_filesystem(
            LockdownMode::BestEffort,
        ));

        assert_eperm(Command::new("/bin/true").status(), "exec /bin/true");
        assert_eperm(netlink_socket(), "netlink socket");
    }

    fn threads_and_allowed_sockets_still_work(_dir: &Path) {
        let port = free_port();
        apply_ok(
            &LockdownPolicy::deny_all_filesystem(LockdownMode::BestEffort)
                .with_tcp_bind(port)
                .with_tcp_connect(port),
        );

        // clone3 は ENOSYS → libc が clone へフォールバックしてスレッドを作れる
        let handle = std::thread::spawn(|| 21 * 2);
        assert_eq!(handle.join().expect("thread"), 42);

        // 許可したポートのループバック TCP と UNIX ソケットは使える（MCP 承認コンソールが使う）
        let listener = TcpListener::bind(("127.0.0.1", port)).expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let _client = std::net::TcpStream::connect(addr).expect("connect loopback");
        let _accepted = listener.accept().expect("accept");
        UnixStream::pair().expect("unix socket pair");
    }

    fn strict_mode_is_satisfied(_dir: &Path) {
        let report = apply(&LockdownPolicy::deny_all_filesystem(LockdownMode::Strict))
            .expect("strict lockdown on a Landlock v3+ kernel");
        assert_eq!(report.mode, LockdownMode::Strict);
        assert_eq!(report.seccomp, SeccompState::Enforced);
        assert_denied(std::fs::read_to_string("/etc/passwd"), "read /etc/passwd");
    }

    fn multithreaded_process_is_rejected(_dir: &Path) {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let worker = std::thread::spawn(move || rx.recv().ok());

        let err = apply(&LockdownPolicy::deny_all_filesystem(
            LockdownMode::BestEffort,
        ))
        .expect_err("must refuse while another thread is running");
        assert!(
            matches!(err, LockdownError::MultiThreaded { threads } if threads >= 2),
            "{err}"
        );
        // 何も適用されていない
        std::fs::read_to_string("/etc/passwd").expect("fs still accessible");
        netlink_socket().expect("seccomp not applied");

        drop(tx);
        worker.join().expect("worker");
    }

    fn off_mode_applies_nothing(_dir: &Path) {
        let report = apply(&LockdownPolicy::deny_all_filesystem(LockdownMode::Off)).expect("off");
        assert_eq!(report.landlock, LandlockState::Disabled);
        assert_eq!(report.seccomp, SeccompState::Disabled);
        std::fs::read_to_string("/etc/passwd").expect("fs accessible");
        assert!(Command::new("/bin/true").status().expect("exec").success());
    }

    fn display_session_allows_drivers_but_not_user_data(_dir: &Path) {
        apply_ok(&LockdownPolicy::display_session(LockdownMode::BestEffort));

        // GPU ドライバの読み込みに必要な場所は読める
        std::fs::read_dir("/usr/lib").expect("list /usr/lib");
        std::fs::read_dir("/sys/class").expect("list /sys/class");
        if Path::new("/etc/ld.so.cache").exists() {
            std::fs::read("/etc/ld.so.cache").expect("read ld.so.cache");
        }
        // それ以外の /etc・/proc・一時ディレクトリ・/dev の他のノードは読めない
        assert_denied(std::fs::read_to_string("/etc/passwd"), "read /etc/passwd");
        assert_denied(
            std::fs::read("/proc/self/environ"),
            "read /proc/self/environ",
        );
        assert_denied(std::fs::read_dir(std::env::temp_dir()), "list the temp dir");
        assert_denied(std::fs::File::open("/dev/null"), "open /dev/null");
        // 読み取り専用の場所には書けない
        assert_denied(
            std::fs::write("/sys/penumbra-test", "x"),
            "write under /sys",
        );
        // seccomp も同じ拒否リスト
        assert_eperm(Command::new("/bin/true").status(), "exec /bin/true");
    }

    /// PID 1 の許可リスト（ADR-0085）：ランタイムが使うものは動き、一覧にないものは ENOSYS
    /// （拒否リストにも一致するものも、最後に入れた許可リストの ENOSYS になる）。
    fn syscall_allowlist_runs_the_runtime_and_refuses_the_rest(_dir: &Path) {
        let report = apply(
            &LockdownPolicy::deny_all_filesystem(LockdownMode::Strict).with_syscall_allowlist(),
        );
        if cfg!(not(target_arch = "x86_64")) {
            // 採取したのは x86_64 だけなので、ほかでは strict が満たせない
            assert!(
                matches!(report, Err(LockdownError::StrictUnsatisfied(_))),
                "{report:?}"
            );
            return;
        }
        let report = report.expect("strict lockdown with the allowlist");
        assert!(report.seccomp_allowlist, "{report}");
        assert!(report.to_string().contains("seccomp_allowlist=true"));

        // スレッド・同期・出力は使える
        let handle = std::thread::spawn(|| 21 * 2);
        assert_eq!(handle.join().expect("thread"), 42);
        println!("stdout still works");

        // 一覧にない socket は ENOSYS（PID 1 のランタイムはソケットを使わない）
        let enosys = Some(rustix::io::Errno::NOSYS.raw_os_error());
        let err = TcpListener::bind("127.0.0.1:0").expect_err("socket is not allowed");
        assert_eq!(err.raw_os_error(), enosys, "{err}");
        let err = netlink_socket().expect_err("netlink socket");
        assert_eq!(err.raw_os_error(), enosys, "{err}");
        // 子プロセスは作れない（`CLONE_THREAD` のない clone が ENOSYS。exec まで行かない）
        let err = Command::new("/bin/true")
            .status()
            .expect_err("no process can be started");
        assert_eq!(err.raw_os_error(), enosys, "{err}");
    }

    fn tcp_follows_the_policy_ports(_dir: &Path) {
        let has_net = kernel_has_landlock_net();
        let allowed = free_port();
        // 封鎖前に開いた待ち受けは封鎖後も残る。ここへの connect は許可しない
        let other = TcpListener::bind("127.0.0.1:0").expect("bind before lockdown");
        let other_addr = other.local_addr().expect("local addr");

        let report = apply(
            &LockdownPolicy::deny_all_filesystem(LockdownMode::BestEffort)
                .with_tcp_bind(allowed)
                .with_tcp_connect(allowed),
        )
        .expect("apply lockdown");
        if !has_net {
            assert_eq!(report.landlock_net, LandlockState::NotEnforced, "{report}");
            println!("network rules need Linux 6.7+; only the report was checked");
            return;
        }
        assert_eq!(
            report.landlock_net,
            LandlockState::FullyEnforced,
            "{report}"
        );

        // 許可したポートでは bind も connect もできる
        let listener = TcpListener::bind(("127.0.0.1", allowed)).expect("bind the allowed port");
        let _client =
            std::net::TcpStream::connect(("127.0.0.1", allowed)).expect("connect the allowed port");
        let _accepted = listener.accept().expect("accept");

        // それ以外のポートへの bind（一時ポートを含む）と connect は拒否される
        assert_denied(TcpListener::bind("127.0.0.1:0"), "bind an ephemeral port");
        assert_denied(
            TcpListener::bind(("127.0.0.1", free_port_after_lockdown(allowed))),
            "bind another port",
        );
        assert_denied(
            std::net::TcpStream::connect(other_addr),
            "connect another port",
        );
        // UNIX ソケットは対象外
        UnixStream::pair().expect("unix socket pair");
    }

    /// 封鎖後は一時ポートを bind できないので、許可したポートの隣を使う（使用中でも拒否が先に来る）。
    fn free_port_after_lockdown(allowed: u16) -> u16 {
        allowed.checked_add(1).unwrap_or(allowed - 1)
    }
}
