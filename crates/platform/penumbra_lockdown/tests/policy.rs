//! プロセスを封鎖しない範囲のテスト（全プラットフォーム・Miri 対象）。

use penumbra_lockdown::{
    LandlockState, LockdownError, LockdownMode, LockdownPolicy, LockdownReport, SeccompState, apply,
};

#[test]
fn mode_parses_cli_values_and_round_trips() {
    for mode in [
        LockdownMode::Off,
        LockdownMode::BestEffort,
        LockdownMode::Strict,
    ] {
        assert_eq!(mode.as_str().parse::<LockdownMode>().expect("parse"), mode);
    }
    assert_eq!(LockdownMode::default(), LockdownMode::BestEffort);
}

#[test]
fn unknown_mode_is_rejected() {
    let err = "permissive".parse::<LockdownMode>().expect_err("unknown");
    assert!(matches!(err, LockdownError::InvalidMode(ref m) if m == "permissive"));
}

#[test]
fn default_policy_allows_no_paths() {
    let policy = LockdownPolicy::deny_all_filesystem(LockdownMode::Strict);
    assert_eq!(
        policy,
        LockdownPolicy {
            mode: LockdownMode::Strict,
            read_only_paths: Vec::new(),
            read_write_paths: Vec::new(),
            tcp_bind_ports: Vec::new(),
            tcp_connect_ports: Vec::new(),
            allow_power_off: false,
            syscall_allowlist: false,
        }
    );
}

#[test]
fn display_session_allows_only_devices_and_driver_files() {
    use std::path::Path;
    let policy = LockdownPolicy::display_session(LockdownMode::Strict);
    assert_eq!(policy.mode, LockdownMode::Strict);
    let rw: Vec<&Path> = policy
        .read_write_paths
        .iter()
        .map(std::path::PathBuf::as_path)
        .collect();
    assert_eq!(rw, [Path::new("/dev/dri"), Path::new("/dev/input")]);

    let ro = &policy.read_only_paths;
    for needed in [
        "/usr/lib",
        "/usr/share/vulkan",
        "/etc/ld.so.cache",
        "/sys",
        "/run/udev",
    ] {
        assert!(
            ro.iter().any(|p| p == Path::new(needed)),
            "{needed} must be readable"
        );
    }
    // /etc 全体・/proc・/dev 全体・/home・/root・/tmp は許可しない
    for denied in [
        "/", "/etc", "/proc", "/dev", "/home", "/root", "/tmp", "/var",
    ] {
        assert!(
            !ro.iter()
                .chain(&policy.read_write_paths)
                .any(|p| p == Path::new(denied)),
            "{denied} must not be allowed"
        );
    }
    // 書き込みも実行も許可するのはデバイスノードの下だけ
    assert!(
        policy
            .read_write_paths
            .iter()
            .all(|p| p.starts_with("/dev/"))
    );
}

#[test]
fn the_syscall_allowlist_is_opt_in() {
    assert!(!LockdownPolicy::deny_all_filesystem(LockdownMode::Strict).syscall_allowlist);
    assert!(!LockdownPolicy::display_session(LockdownMode::Strict).syscall_allowlist);
    let pid1 = LockdownPolicy::deny_all_filesystem(LockdownMode::Strict)
        .with_power_off()
        .with_syscall_allowlist();
    assert!(pid1.syscall_allowlist && pid1.allow_power_off);
}

#[cfg(not(target_os = "linux"))]
#[test]
fn non_linux_strict_with_the_allowlist_is_rejected() {
    let err =
        apply(&LockdownPolicy::deny_all_filesystem(LockdownMode::Strict).with_syscall_allowlist())
            .expect_err("no seccomp off Linux");
    assert!(matches!(err, LockdownError::StrictUnsatisfied(_)), "{err}");
}

#[test]
fn power_off_is_opt_in() {
    assert!(!LockdownPolicy::deny_all_filesystem(LockdownMode::Strict).allow_power_off);
    assert!(!LockdownPolicy::display_session(LockdownMode::Strict).allow_power_off);
    let pid1 = LockdownPolicy::deny_all_filesystem(LockdownMode::Strict).with_power_off();
    assert!(pid1.allow_power_off);
    assert!(pid1.read_only_paths.is_empty() && pid1.read_write_paths.is_empty());
}

#[test]
fn off_mode_reports_disabled() {
    let report = apply(&LockdownPolicy::deny_all_filesystem(LockdownMode::Off)).expect("off");
    assert_eq!(
        report,
        LockdownReport {
            mode: LockdownMode::Off,
            landlock: LandlockState::Disabled,
            landlock_net: LandlockState::Disabled,
            seccomp: SeccompState::Disabled,
            seccomp_allowlist: false,
        }
    );
    assert!(!report.is_fully_enforced());
}

#[test]
fn fully_enforced_requires_both_layers() {
    let mut report = LockdownReport {
        mode: LockdownMode::BestEffort,
        landlock: LandlockState::FullyEnforced,
        landlock_net: LandlockState::FullyEnforced,
        seccomp: SeccompState::Enforced,
        seccomp_allowlist: false,
    };
    assert!(report.is_fully_enforced());
    report.landlock = LandlockState::PartiallyEnforced;
    assert!(!report.is_fully_enforced());
    report.landlock = LandlockState::FullyEnforced;
    report.landlock_net = LandlockState::NotEnforced;
    assert!(
        !report.is_fully_enforced(),
        "a kernel without network rules is not fully enforced"
    );
}

#[test]
fn tcp_is_denied_by_default_and_ports_are_opt_in() {
    for policy in [
        LockdownPolicy::deny_all_filesystem(LockdownMode::Strict),
        LockdownPolicy::display_session(LockdownMode::Strict),
    ] {
        assert!(policy.tcp_bind_ports.is_empty() && policy.tcp_connect_ports.is_empty());
    }
    let console = LockdownPolicy::deny_all_filesystem(LockdownMode::BestEffort)
        .with_tcp_bind(0)
        .with_tcp_connect(7000)
        .with_tcp_connect(7001);
    assert_eq!(console.tcp_bind_ports, [0]);
    assert_eq!(console.tcp_connect_ports, [7000, 7001]);
}

#[cfg(not(target_os = "linux"))]
#[test]
fn non_linux_best_effort_reports_unsupported() {
    let report = apply(&LockdownPolicy::deny_all_filesystem(
        LockdownMode::BestEffort,
    ))
    .expect("best effort");
    assert_eq!(report.landlock, LandlockState::Unsupported);
    assert_eq!(report.seccomp, SeccompState::Unsupported);
}

#[cfg(not(target_os = "linux"))]
#[test]
fn non_linux_strict_is_rejected() {
    let err = apply(&LockdownPolicy::deny_all_filesystem(LockdownMode::Strict))
        .expect_err("strict must fail without Landlock/seccomp");
    assert!(matches!(err, LockdownError::StrictUnsatisfied(_)), "{err}");
}
