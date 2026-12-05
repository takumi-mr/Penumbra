use penumbra_capability::SideEffectLevel;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// 動的リスク評価で検知された個別要因。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RiskFactor {
    /// アクション自体の基本リスクスコア。
    BaseActionRisk { score: u8 },
    /// 信頼済み宛先リストに含まれない外部宛先への通信・デプロイ。
    UnknownExternalDestination { destination: String, penalty: u8 },
    /// 自動通過可能な金額上限を超過した操作。
    MonetaryLimitExceeded {
        amount: u64,
        limit: u64,
        penalty: u8,
    },
    /// トークンの副作用予算（`max_effect_budget`）消費率が80%以上に達した状態。
    HighBudgetUtilization {
        used_after: u32,
        limit: u32,
        penalty: u8,
    },
    /// 1回の操作で発生する状態差分（`StateDiff`）が閾値を超えた大量変更。
    LargeStateDiff {
        changed_entries: usize,
        threshold: usize,
        penalty: u8,
    },
    /// 機密リソースプレフィックス（`/system/` 等）へのアクセス。
    SensitiveResourcePath {
        resource: String,
        pattern: String,
        penalty: u8,
    },
}

/// 動的リスク評価に基づく実行判定結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RiskDecision {
    /// 通常経路（`ReadOnly` は即時実行、`Reversible` は `ShadowBranch` 隔離）を許可。
    Allow,
    /// `ShadowBranch` を凍結し、カーネル保護 UI（`Secure Chrome`）での人間承認を要求。
    RequireApproval,
    /// 極端な高リスクのため即座に拒否（`ShadowBranch`・予算を更新しない）。
    Deny,
}

/// 動的リスク評価の結果レポート。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskAssessment {
    pub effective_score: u8,
    pub decision: RiskDecision,
    pub factors: Vec<RiskFactor>,
    pub summary: String,
}

/// OS ランタイムへ設定する動的リスクエスカレーション＆承認ポリシー。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskPolicy {
    /// 許可済み外部宛先の集合（例: `https://trusted.local`・`https://api.example/v1/`）。
    ///
    /// 宛先は、項目と完全一致するか、項目の下位（区切り `/`・`?`・`#` の先）にある場合だけ信頼する。
    /// 別のホストやポートは一致しない。項目より下の部分に `..` を含む宛先も信頼しない。
    pub trusted_destinations: BTreeSet<String>,
    /// 機密リソースとみなすパスプレフィックス一覧。
    pub sensitive_resource_prefixes: Vec<String>,
    /// 自動通過を許容する金額上限。
    pub max_auto_monetary_amount: u64,
    /// 大量差分とみなす `StateDiff` エントリ数の閾値（`0` で無効）。
    pub large_diff_threshold: usize,
    /// `Reversible` 操作を人間承認へエスカレーションするスコア閾値（`0..=100`）。
    pub escalate_threshold: u8,
    /// スコアがこの閾値以上の場合に即時拒否する（`None` なら即時拒否せず承認ゲートへ送る）。
    pub hard_deny_threshold: Option<u8>,
    pub unknown_destination_penalty: u8,
    pub monetary_exceeded_penalty: u8,
    pub high_budget_penalty: u8,
    pub large_diff_penalty: u8,
    pub sensitive_resource_penalty: u8,
}

impl Default for RiskPolicy {
    fn default() -> Self {
        Self {
            trusted_destinations: BTreeSet::new(),
            sensitive_resource_prefixes: vec!["/system/".to_string()],
            max_auto_monetary_amount: 10_000,
            large_diff_threshold: 10,
            escalate_threshold: 70,
            hard_deny_threshold: None,
            unknown_destination_penalty: 30,
            monetary_exceeded_penalty: 40,
            high_budget_penalty: 20,
            large_diff_penalty: 25,
            sensitive_resource_penalty: 30,
        }
    }
}

/// リスク評価時に `RiskEvaluator::evaluate` へ渡す入力コンテキスト。
#[derive(Debug, Clone)]
pub struct RiskEvalContext<'a> {
    pub action_name: &'a str,
    pub resource: &'a str,
    pub side_effect: SideEffectLevel,
    pub base_risk_score: u8,
    pub external_destination: Option<&'a str>,
    pub monetary_amount: Option<u64>,
    pub used_budget_after: u32,
    pub max_effect_budget: u32,
    pub diff_entry_count: usize,
}

/// `dest` が信頼済みの項目 `trusted` そのもの、またはその下位かを判定する。
///
/// 単純な前方一致では `https://trusted.local` が `https://trusted.local.evil.example` にも一致する。
fn is_within(dest: &str, trusted: &str) -> bool {
    if trusted.is_empty() {
        return false;
    }
    let Some(rest) = dest.strip_prefix(trusted) else {
        return false;
    };
    if rest.is_empty() {
        return true;
    }
    (trusted.ends_with('/') || rest.starts_with(['/', '?', '#'])) && !has_dot_dot_segment(rest)
}

/// パス部分（`?`・`#` より前）に、親を指すセグメントがあるか。`%2e` で書かれた点と `\` も数える。
fn has_dot_dot_segment(rest: &str) -> bool {
    let path = rest.split(['?', '#']).next().unwrap_or_default();
    path.to_ascii_lowercase()
        .replace("%2e", ".")
        .replace("%2f", "/")
        .replace("%5c", "/")
        .split(['/', '\\'])
        .any(|segment| segment == "..")
}

/// 純粋・決定論的な動的リスク評価器（外部 I/O・時刻・乱数を持たない）。
#[derive(Debug, Clone, Copy, Default)]
pub struct RiskEvaluator;

impl RiskEvaluator {
    /// 現在のポリシーと実行コンテキストから動的リスクスコアと承認判定を算出する。
    pub fn evaluate(policy: &RiskPolicy, ctx: &RiskEvalContext<'_>) -> RiskAssessment {
        let mut score: u16 = u16::from(ctx.base_risk_score);
        let mut factors = Vec::new();

        if ctx.base_risk_score > 0 {
            factors.push(RiskFactor::BaseActionRisk {
                score: ctx.base_risk_score,
            });
        }

        if let Some(dest) = ctx.external_destination {
            let is_trusted = policy
                .trusted_destinations
                .iter()
                .any(|trusted| is_within(dest, trusted));
            if !is_trusted {
                let penalty = policy.unknown_destination_penalty;
                score = score.saturating_add(u16::from(penalty));
                factors.push(RiskFactor::UnknownExternalDestination {
                    destination: dest.to_string(),
                    penalty,
                });
            }
        }

        if let Some(amount) = ctx.monetary_amount {
            if amount > policy.max_auto_monetary_amount {
                let penalty = policy.monetary_exceeded_penalty;
                score = score.saturating_add(u16::from(penalty));
                factors.push(RiskFactor::MonetaryLimitExceeded {
                    amount,
                    limit: policy.max_auto_monetary_amount,
                    penalty,
                });
            }
        }

        if ctx.max_effect_budget > 0
            && ctx.side_effect != SideEffectLevel::ReadOnly
            && u64::from(ctx.used_budget_after).saturating_mul(100)
                >= u64::from(ctx.max_effect_budget).saturating_mul(80)
        {
            let penalty = policy.high_budget_penalty;
            score = score.saturating_add(u16::from(penalty));
            factors.push(RiskFactor::HighBudgetUtilization {
                used_after: ctx.used_budget_after,
                limit: ctx.max_effect_budget,
                penalty,
            });
        }

        if policy.large_diff_threshold > 0 && ctx.diff_entry_count >= policy.large_diff_threshold {
            let penalty = policy.large_diff_penalty;
            score = score.saturating_add(u16::from(penalty));
            factors.push(RiskFactor::LargeStateDiff {
                changed_entries: ctx.diff_entry_count,
                threshold: policy.large_diff_threshold,
                penalty,
            });
        }

        if let Some(pattern) = policy
            .sensitive_resource_prefixes
            .iter()
            .find(|prefix| ctx.resource.starts_with(prefix.as_str()))
        {
            let penalty = policy.sensitive_resource_penalty;
            score = score.saturating_add(u16::from(penalty));
            factors.push(RiskFactor::SensitiveResourcePath {
                resource: ctx.resource.to_string(),
                pattern: pattern.clone(),
                penalty,
            });
        }

        let effective_score = score.min(100) as u8;

        // 不変条件 4: Irreversible 操作はスコアに関わらず必ず人間承認を必要とする。
        let decision = if policy
            .hard_deny_threshold
            .is_some_and(|threshold| effective_score >= threshold)
        {
            RiskDecision::Deny
        } else if ctx.side_effect == SideEffectLevel::Irreversible
            || (ctx.side_effect == SideEffectLevel::Reversible
                && effective_score >= policy.escalate_threshold)
        {
            RiskDecision::RequireApproval
        } else {
            RiskDecision::Allow
        };

        let summary = format!(
            "decision={decision:?} action='{}' score={effective_score}/100 factors={}",
            ctx.action_name,
            factors.len()
        );

        RiskAssessment {
            effective_score,
            decision,
            factors,
            summary,
        }
    }
}
