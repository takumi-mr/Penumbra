//! Linux 実装：Landlock → seccomp の順に適用する。

use crate::{LandlockState, LockdownError, LockdownMode, LockdownPolicy, LockdownReport};
use landlock::{
    ABI, Access, AccessFs, AccessNet, BitFlags, CompatLevel, Compatible, NetPort, Ruleset,
    RulesetAttr, RulesetCreatedAttr, RulesetError, RulesetStatus, Scope, path_beneath_rules,
};

/// ベストエフォートで要求する最新の Landlock ABI。
const LATEST_ABI: ABI = ABI::V9;
/// `Strict` で必須とする Landlock ABI。v3 で `truncate(2)` が制御対象に加わり、
/// 許可外ファイルの読み取り・書き込み・作成・削除・切り詰め・実行をすべて拒否できる。
const STRICT_ABI: ABI = ABI::V3;

pub(crate) fn apply(policy: &LockdownPolicy) -> Result<LockdownReport, LockdownError> {
    // Landlock 適用後は /proc も読めなくなるため、先にスレッド数を確認する。
    let threads = thread_count()?;
    if threads > 1 {
        return Err(LockdownError::MultiThreaded { threads });
    }

    let landlock = apply_landlock(policy)?;
    let landlock_net = apply_landlock_net(policy)?;
    let (seccomp, seccomp_allowlist) =
        crate::seccomp::apply(policy.allow_power_off, policy.syscall_allowlist)?;
    Ok(LockdownReport {
        mode: policy.mode,
        landlock,
        landlock_net,
        seccomp,
        seccomp_allowlist,
    })
}

fn thread_count() -> Result<usize, LockdownError> {
    let status = std::fs::read_to_string("/proc/self/status")
        .map_err(|e| LockdownError::Landlock(format!("cannot read /proc/self/status: {e}")))?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("Threads:"))
        .and_then(|v| v.trim().parse().ok())
        .ok_or_else(|| LockdownError::Landlock("Threads: missing in /proc/self/status".into()))
}

fn apply_landlock(policy: &LockdownPolicy) -> Result<LandlockState, LockdownError> {
    let err = |e: RulesetError| LockdownError::Landlock(e.to_string());

    let mut ruleset = Ruleset::default();
    if policy.mode == LockdownMode::Strict {
        ruleset = ruleset
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(AccessFs::from_all(STRICT_ABI))
            .map_err(err)?;
    }
    let read_only: BitFlags<AccessFs> = AccessFs::ReadFile | AccessFs::ReadDir;
    let read_write: BitFlags<AccessFs> = AccessFs::from_all(LATEST_ABI)
        & !(AccessFs::Execute | AccessFs::MakeChar | AccessFs::MakeBlock);

    let status = ruleset
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(AccessFs::from_all(LATEST_ABI))
        .map_err(err)?
        // シグナル送信と抽象 UNIX ソケット接続をこのドメイン内へ閉じ込める（ABI v6 以降）。
        .scope(Scope::Signal | Scope::AbstractUnixSocket)
        .map_err(err)?
        .create()
        .map_err(err)?
        .add_rules(path_beneath_rules(&policy.read_only_paths, read_only))
        .map_err(err)?
        .add_rules(path_beneath_rules(&policy.read_write_paths, read_write))
        .map_err(err)?
        .restrict_self()
        .map_err(err)?;

    Ok(landlock_state(&status.ruleset))
}

/// TCP の bind / connect を許可したポートに限る（ABI v4）。ファイルシステムとは別のルールセットに
/// して、適用できたかどうかを別に報告する。ABI v4 未満のカーネルでは何も制限せず
/// `NotEnforced` を返す（`Strict` でも必須にしない、ADR-0084）。
fn apply_landlock_net(policy: &LockdownPolicy) -> Result<LandlockState, LockdownError> {
    let err = |e: RulesetError| LockdownError::Landlock(e.to_string());
    let rules = |ports: &[u16], access: AccessNet| {
        ports
            .iter()
            .map(move |&port| Ok::<_, RulesetError>(NetPort::new(port, access)))
            .collect::<Vec<_>>()
    };

    let status = Ruleset::default()
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(AccessNet::from_all(LATEST_ABI))
        .map_err(err)?
        .create()
        .map_err(err)?
        .add_rules(rules(&policy.tcp_bind_ports, AccessNet::BindTcp))
        .map_err(err)?
        .add_rules(rules(&policy.tcp_connect_ports, AccessNet::ConnectTcp))
        .map_err(err)?
        .restrict_self()
        .map_err(err)?;
    Ok(landlock_state(&status.ruleset))
}

fn landlock_state(status: &RulesetStatus) -> LandlockState {
    match status {
        RulesetStatus::FullyEnforced => LandlockState::FullyEnforced,
        RulesetStatus::PartiallyEnforced => LandlockState::PartiallyEnforced,
        RulesetStatus::NotEnforced => LandlockState::NotEnforced,
    }
}
