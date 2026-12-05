//! 純粋コア（HLC・リスク評価・永続コレクション）の Miri 検証。

use penumbra_capability::SideEffectLevel;
use penumbra_core::core_types::{HlcTimestamp, Revision};
use penumbra_core::risk::{RiskDecision, RiskEvalContext, RiskEvaluator, RiskFactor, RiskPolicy};

#[test]
fn miri_hlc_monotonicity_and_revision_ordering() {
    // 注入された現在時刻（ADR-0048）
    const NOW: u64 = 2_000;
    let mut local = HlcTimestamp {
        physical_ms: 1_000,
        logical: 0,
        node_id: 1,
    };
    let t1 = local.tick(NOW);
    let t2 = local.tick(NOW);
    assert!(t2 > t1);

    let remote = HlcTimestamp {
        physical_ms: t2.physical_ms + 500,
        logical: 7,
        node_id: 2,
    };
    let merged = local.merge(remote, NOW);
    assert!(merged > remote);
    assert!(merged > t2);

    let r0 = Revision::default();
    let r1 = r0.next();
    assert_eq!(r1, Revision(1));
}

#[test]
fn miri_risk_evaluator_escalation_and_hard_deny() {
    let mut policy = RiskPolicy::default();
    policy
        .trusted_destinations
        .insert("https://trusted.local".to_string());

    // 1. 低リスク Reversible は自動通過 (Allow)
    let low_rev = RiskEvaluator::evaluate(
        &policy,
        &RiskEvalContext {
            action_name: "workspace.add_task",
            resource: "/workspace/tasks/T-1",
            side_effect: SideEffectLevel::Reversible,
            base_risk_score: 15,
            external_destination: None,
            monetary_amount: None,
            used_budget_after: 1,
            max_effect_budget: 20,
            diff_entry_count: 1,
        },
    );
    assert_eq!(low_rev.decision, RiskDecision::Allow);
    assert_eq!(low_rev.effective_score, 15);

    // 2. 未知外部宛先 + 高予算消費率 + 大量差分で Reversible が RequireApproval へ昇格
    let escalated = RiskEvaluator::evaluate(
        &policy,
        &RiskEvalContext {
            action_name: "workspace.sync_external",
            resource: "/workspace/sync",
            side_effect: SideEffectLevel::Reversible,
            base_risk_score: 10,
            external_destination: Some("https://unknown.example/webhook"),
            monetary_amount: None,
            used_budget_after: 16,
            max_effect_budget: 20,
            diff_entry_count: 12,
        },
    );
    assert_eq!(escalated.decision, RiskDecision::RequireApproval);
    assert_eq!(escalated.effective_score, 85); // 10 + 30 + 20 + 25
    assert!(escalated.factors.iter().any(|f| matches!(
        f,
        RiskFactor::UnknownExternalDestination { destination, .. } if destination == "https://unknown.example/webhook"
    )));
    assert!(
        escalated
            .factors
            .iter()
            .any(|f| matches!(f, RiskFactor::HighBudgetUtilization { .. }))
    );
    assert!(
        escalated
            .factors
            .iter()
            .any(|f| matches!(f, RiskFactor::LargeStateDiff { .. }))
    );

    // 3. 信頼済み宛先なら未知宛先ペナルティなし、金額上限超過のみでスコア加算
    let monetary = RiskEvaluator::evaluate(
        &policy,
        &RiskEvalContext {
            action_name: "billing.transfer",
            resource: "/system/billing/payout",
            side_effect: SideEffectLevel::Reversible,
            base_risk_score: 10,
            external_destination: Some("https://trusted.local/payout"),
            monetary_amount: Some(50_000),
            used_budget_after: 1,
            max_effect_budget: 20,
            diff_entry_count: 1,
        },
    );
    assert_eq!(monetary.decision, RiskDecision::RequireApproval);
    assert_eq!(monetary.effective_score, 80); // 10 + 40(monetary) + 30(/system/)
    assert!(
        monetary
            .factors
            .iter()
            .any(|f| matches!(f, RiskFactor::MonetaryLimitExceeded { .. }))
    );
    assert!(
        monetary
            .factors
            .iter()
            .any(|f| matches!(f, RiskFactor::SensitiveResourcePath { .. }))
    );

    // 4. 不変条件 4: Irreversible はスコアが低くても必ず RequireApproval
    let low_irrev = RiskEvaluator::evaluate(
        &policy,
        &RiskEvalContext {
            action_name: "workspace.notify",
            resource: "/workspace/notify",
            side_effect: SideEffectLevel::Irreversible,
            base_risk_score: 10,
            external_destination: Some("https://trusted.local/hook"),
            monetary_amount: None,
            used_budget_after: 1,
            max_effect_budget: 20,
            diff_entry_count: 0,
        },
    );
    assert_eq!(low_irrev.decision, RiskDecision::RequireApproval);

    // 5. hard_deny_threshold による極端な高リスクの即時拒否
    policy.hard_deny_threshold = Some(90);
    let denied = RiskEvaluator::evaluate(
        &policy,
        &RiskEvalContext {
            action_name: "workspace.publish_release",
            resource: "/system/releases/v9",
            side_effect: SideEffectLevel::Irreversible,
            base_risk_score: 85,
            external_destination: Some("https://evil.example"),
            monetary_amount: None,
            used_budget_after: 5,
            max_effect_budget: 20,
            diff_entry_count: 1,
        },
    );
    assert_eq!(denied.decision, RiskDecision::Deny);
    assert_eq!(denied.effective_score, 100);
}

/// 信頼済み宛先の一致は区切りの位置までで、似た名前のホストや別のポートは未知の宛先になる。
#[test]
fn miri_trusted_destinations_match_only_at_a_boundary() {
    let is_unknown = |trusted: &str, dest: &str| {
        let mut policy = RiskPolicy::default();
        policy.trusted_destinations.insert(trusted.to_string());
        RiskEvaluator::evaluate(
            &policy,
            &RiskEvalContext {
                action_name: "workspace.sync_external",
                resource: "/workspace/sync",
                side_effect: SideEffectLevel::Reversible,
                base_risk_score: 10,
                external_destination: Some(dest),
                monetary_amount: None,
                used_budget_after: 1,
                max_effect_budget: 20,
                diff_entry_count: 1,
            },
        )
        .factors
        .iter()
        .any(|f| matches!(f, RiskFactor::UnknownExternalDestination { .. }))
    };

    for (trusted, dest) in [
        ("https://trusted.local", "https://trusted.local"),
        ("https://trusted.local", "https://trusted.local/hook"),
        ("https://trusted.local", "https://trusted.local?q=1"),
        ("https://trusted.local/api", "https://trusted.local/api/v1"),
        ("https://trusted.local/api/", "https://trusted.local/api/v1"),
        (
            "https://trusted.local",
            "https://trusted.local/a..b?next=../x",
        ),
        ("git:origin", "git:origin"),
    ] {
        assert!(!is_unknown(trusted, dest), "{trusted} should cover {dest}");
    }

    for (trusted, dest) in [
        (
            "https://trusted.local",
            "https://trusted.local.evil.example",
        ),
        ("https://trusted.local", "https://trusted.localhost/hook"),
        ("https://trusted.local", "https://trusted.local:8443/hook"),
        (
            "https://trusted.local",
            "https://trusted.local@evil.example",
        ),
        (
            "https://trusted.local/api",
            "https://trusted.local/api-admin",
        ),
        (
            "https://trusted.local/api",
            "https://trusted.local/api/../admin",
        ),
        (
            "https://trusted.local/api/",
            "https://trusted.local/api/%2E%2e/admin",
        ),
        (
            "https://trusted.local/api",
            "https://trusted.local/api/..%2fadmin",
        ),
        (
            "https://trusted.local/api",
            "https://trusted.local/api/..\\admin",
        ),
        ("https://trusted.local/api/", "https://trusted.local/api"),
        ("git:origin", "git:origin-mirror"),
        ("", "https://evil.example"),
    ] {
        assert!(is_unknown(trusted, dest), "{trusted} must not cover {dest}");
    }
}

/// 回帰テスト：永続データ構造（`imbl`）の中間挿入・削除・ノード分割・構造共有下の変更が
/// Stacked Borrows 違反（UB）を起こさないことを Miri で検証する。
/// 旧依存の `im 15.1`（`sized-chunks 0.6.5`）では `Chunk::insert` のシフト処理で UB が発生していた。
#[test]
fn miri_persistent_collections_shift_split_and_structural_sharing() {
    // 逆順＋交互挿入で既存要素のシフトを強制し、チャンク容量（64）超えでノード分割も発生させる
    let mut map: imbl::OrdMap<u32, String> = imbl::OrdMap::new();
    for i in (0..80u32).rev().filter(|i| i % 2 == 0) {
        map.insert(i, format!("v{i}"));
    }
    for i in (0..80u32).filter(|i| i % 2 == 1) {
        map.insert(i, format!("v{i}"));
    }
    assert_eq!(map.len(), 80);
    assert_eq!(
        map.keys().copied().collect::<Vec<_>>(),
        (0..80).collect::<Vec<_>>()
    );

    // 構造共有したフォークを変更しても元は不変（Copy-on-Write）
    let snapshot = map.clone();
    for i in (10..70u32).step_by(3) {
        map.remove(&i);
    }
    map.insert(1_000, "tail".to_string());
    assert_eq!(snapshot.len(), 80);
    assert_eq!(snapshot.get(&10).map(String::as_str), Some("v10"));
    assert!(!map.contains_key(&10));
    assert_eq!(map.len(), 80 - 20 + 1);

    // Vector の先頭・末尾・中間操作とフォーク
    let mut vector: imbl::Vector<u32> = (0..70).collect();
    let fork = vector.clone();
    vector.push_front(999);
    vector.insert(35, 555);
    vector.remove(10);
    vector.push_back(777);
    assert_eq!(fork.len(), 70);
    assert_eq!(fork[10], 10);
    assert_eq!(vector.len(), 72);
    assert_eq!(vector.front(), Some(&999));
    assert_eq!(vector.back(), Some(&777));
}
