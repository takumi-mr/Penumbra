//! The acceptance policy is pure: the same inputs give the same answer on every replica
//! (`feat/approval-acceptance-policy`, ADR-0088). Miri が実行できる。

use penumbra_core::approval::{AcceptancePolicy, ApprovalLimits, ApprovalRequirement, LimitBreach};

fn tiered(agent_only_max_risk: u8, agent_then_human_max_risk: u8) -> AcceptancePolicy {
    AcceptancePolicy {
        agent_only_max_risk,
        agent_then_human_max_risk,
        limits: ApprovalLimits::default(),
    }
}

#[test]
fn the_default_policy_lets_an_agent_approve_any_reversible_branch() {
    let policy = AcceptancePolicy::default();
    for score in [0, 50, 100, u8::MAX] {
        assert_eq!(
            policy.requirement(score, false),
            ApprovalRequirement::AgentOnly
        );
    }
}

#[test]
fn risk_thresholds_pick_the_requirement() {
    let policy = tiered(20, 50);
    assert_eq!(policy.requirement(0, false), ApprovalRequirement::AgentOnly);
    assert_eq!(
        policy.requirement(20, false),
        ApprovalRequirement::AgentOnly
    );
    assert_eq!(
        policy.requirement(21, false),
        ApprovalRequirement::AgentThenHuman
    );
    assert_eq!(
        policy.requirement(50, false),
        ApprovalRequirement::AgentThenHuman
    );
    assert_eq!(
        policy.requirement(51, false),
        ApprovalRequirement::HumanOnly
    );
}

#[test]
fn an_irreversible_effect_always_needs_a_human() {
    for policy in [AcceptancePolicy::default(), tiered(100, 100), tiered(0, 0)] {
        assert_eq!(policy.requirement(0, true), ApprovalRequirement::HumanOnly);
    }
}

#[test]
fn a_misordered_policy_errs_toward_the_human() {
    // The agent-only ceiling is above the pair's ceiling.
    let policy = tiered(80, 30);
    assert_eq!(
        policy.requirement(40, false),
        ApprovalRequirement::HumanOnly
    );
}

#[test]
fn unlimited_limits_never_refuse() {
    let limits = ApprovalLimits::default();
    assert_eq!(limits.check(u32::MAX, &[1, 2, 3], 4), Ok(()));
}

#[test]
fn the_lifetime_cap_counts_every_approval() {
    let limits = ApprovalLimits {
        max_per_token: Some(2),
        ..ApprovalLimits::default()
    };
    assert_eq!(limits.check(1, &[], 0), Ok(()));
    assert_eq!(limits.check(2, &[], 0), Err(LimitBreach::Total { max: 2 }));
}

#[test]
fn the_window_cap_counts_only_recent_approvals() {
    let limits = ApprovalLimits {
        max_per_window: Some(2),
        window_ms: 1_000,
        ..ApprovalLimits::default()
    };
    // Two approvals inside the last second: full.
    assert_eq!(
        limits.check(2, &[9_500, 9_900], 10_000),
        Err(LimitBreach::Window {
            max: 2,
            window_ms: 1_000
        })
    );
    // One of them is exactly a window old: it has left the window.
    assert_eq!(limits.check(2, &[9_000, 9_900], 10_000), Ok(()));
    // Nothing recent.
    assert_eq!(limits.check(5, &[1, 2], 10_000), Ok(()));
}

#[test]
fn a_clock_earlier_than_the_window_does_not_underflow() {
    let limits = ApprovalLimits {
        max_per_window: Some(1),
        window_ms: 1_000,
        ..ApprovalLimits::default()
    };
    assert_eq!(
        limits.check(1, &[5], 10),
        Err(LimitBreach::Window {
            max: 1,
            window_ms: 1_000
        })
    );
}
