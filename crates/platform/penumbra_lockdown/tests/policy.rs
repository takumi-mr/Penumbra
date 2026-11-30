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
        }
    );
}

#[test]
fn off_mode_reports_disabled() {
    let report = apply(&LockdownPolicy::deny_all_filesystem(LockdownMode::Off)).expect("off");
    assert_eq!(
        report,
        LockdownReport {
            mode: LockdownMode::Off,
            landlock: LandlockState::Disabled,
            seccomp: SeccompState::Disabled,
        }
    );
    assert!(!report.is_fully_enforced());
}

#[test]
fn fully_enforced_requires_both_layers() {
    let mut report = LockdownReport {
        mode: LockdownMode::BestEffort,
        landlock: LandlockState::FullyEnforced,
        seccomp: SeccompState::Enforced,
    };
    assert!(report.is_fully_enforced());
    report.landlock = LandlockState::PartiallyEnforced;
    assert!(!report.is_fully_enforced());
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
