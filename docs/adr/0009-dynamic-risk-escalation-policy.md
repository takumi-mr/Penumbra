# ADR-0009: Dynamic risk escalation policy

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** PR #3, `risk.rs`, `architecture_docs_part1.md` §4.4, ADR-0002

## Context

Classifying actions by side-effect level alone (ADR-0002) misses risky reversible actions, such as large diffs or edits under sensitive paths. It also treats every irreversible action the same, whatever its destination or amount. The design calls for risk-based escalation so that low-risk work passes automatically and anomalies reach a human.

## Decision

We will evaluate every agent action with a pure, deterministic `RiskEvaluator` against a configurable `RiskPolicy`.

- Risk factors: the action's base risk, an unknown external destination (not in `trusted_destinations`), an amount above `max_auto_monetary_amount`, budget consumption of 80% or more, a diff larger than `large_diff_threshold`, and resources under `sensitive_resource_prefixes`.
- Decisions:
  - Reversible actions whose score is at or above `escalate_threshold` (default 70) are frozen for human approval, even though they are reversible.
  - Scores at or above the optional `hard_deny_threshold` are rejected immediately (`StoreError::RiskPolicyDenied`, `StoreEvent::RiskDenied`).
- The assessment is stored on the branch (`ShadowBranch::escalation`) and exposed in approval events (`risk_factors`). Because of this, `AwaitingApproval::effect_id` becomes optional.
- Policies are injected through `OsCoreStore::spawn_with_policy`. `ActionMeta` gains `external_destination` and `monetary_amount`.

## Consequences

- Fewer approval prompts for routine work and earlier escalation for anomalies.
- Effective risk scores can be higher than an action's base score. Tests must assert "≥ base", not equality.
- Policy tuning, especially trusted destinations, becomes an operational responsibility.
- The evaluator is pure and is covered by Miri tests.
