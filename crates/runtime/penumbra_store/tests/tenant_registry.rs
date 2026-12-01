//! `TenantRegistry` の統合テスト（ADR-0039）。
//! tokio ランタイムを使うため Miri 非対象（`#[cfg_attr(miri, ignore)]` で明示）。

use penumbra_capability::{
    CapabilityAuthority, CapabilityManifest, CapabilityToken, SideEffectLevel,
};
use penumbra_core::risk::RiskPolicy;
use penumbra_core::runtime_model::{DispatchOutcome, StoreError};
use penumbra_demo::{WorkspaceAction, WorkspaceDomain};
use penumbra_store::{StoreHandle, TenantRegistry};
use std::sync::Arc;

fn make_registry() -> TenantRegistry<WorkspaceDomain> {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    TenantRegistry::new(auth, 64)
}

/// `workspace.set_lock` を許可する AI エージェント用トークンを発行する。
fn agent_token(auth: &CapabilityAuthority, subject: &str) -> CapabilityToken {
    auth.approve_manifest(&CapabilityManifest {
        task_name: "TenantRegistry policy test".to_string(),
        justification: "Exercise per-tenant RiskPolicy".to_string(),
        requested_subject: subject.to_string(),
        requested_actions: ["workspace.set_lock"]
            .into_iter()
            .map(String::from)
            .collect(),
        resource_prefix: "/workspace".to_string(),
        max_side_effect: SideEffectLevel::Reversible,
        ttl_ms: 60_000,
        max_effect_budget: 20,
    })
}

/// AI エージェントとして `SetWorkspaceLock`（Reversible、基礎リスクスコア 30）を送る。
async fn dispatch_lock(
    handle: &StoreHandle<WorkspaceDomain>,
    token: CapabilityToken,
) -> Result<DispatchOutcome<WorkspaceDomain>, StoreError> {
    handle
        .dispatch_agent(
            "ai-agent",
            token,
            None,
            WorkspaceAction::SetWorkspaceLock { locked: true },
        )
        .await
}

fn add_task(id: &str, title: &str) -> WorkspaceAction {
    WorkspaceAction::AddTask {
        id: id.to_string(),
        title: title.to_string(),
        priority: 0,
    }
}

// ─── get_or_create の冪等性 ───────────────────────────────────────────────────

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn get_or_create_is_idempotent() {
    let reg = make_registry();

    let h1 = reg.get_or_create("alice").await;
    let h2 = reg.get_or_create("alice").await;

    // h1 経由の変更が h2 から見えれば、両者は同一ストアを指している
    // （初期状態同士の revision 比較では別ストアでも一致してしまう）
    h1.dispatch_human("alice", add_task("alice-t1", "alice-task"))
        .await
        .expect("alice dispatch");
    let snap2 = h2.snapshot();
    assert_eq!(snap2.revision.0, 1);
    assert!(snap2.main_state.tasks.contains_key("alice-t1"));
    assert_eq!(reg.len().await, 1);
}

// ─── テナント間の完全分離 ──────────────────────────────────────────────────────

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn tenants_are_fully_isolated() {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let reg = TenantRegistry::<WorkspaceDomain>::new(auth.clone(), 64);

    let alice = reg.get_or_create("alice").await;
    let bob = reg.get_or_create("bob").await;
    assert_eq!(reg.len().await, 2);

    // alice がタスクを追加してもbobのストアには影響しない
    alice
        .dispatch_human("alice", add_task("alice-t1", "alice-task"))
        .await
        .expect("alice dispatch");

    let alice_snap = alice.snapshot();
    let bob_snap = bob.snapshot();
    // alice は revision 1、bob は revision 0（初期状態）
    assert_eq!(alice_snap.revision.0, 1);
    assert_eq!(bob_snap.revision.0, 0);
    // alice の状態には追加したタスクがあり、bob にはない
    assert!(alice_snap.main_state.tasks.contains_key("alice-t1"));
    assert!(!bob_snap.main_state.tasks.contains_key("alice-t1"));
}

// ─── HLC node_id の一意性 ────────────────────────────────────────────────────

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn each_tenant_gets_unique_node_id() {
    let reg = make_registry();

    let a = reg.get_or_create("alpha").await;
    let b = reg.get_or_create("beta").await;
    let c = reg.get_or_create("gamma").await;

    let na = a.snapshot().hlc.node_id;
    let nb = b.snapshot().hlc.node_id;
    let nc = c.snapshot().hlc.node_id;

    // 全テナントで異なる node_id（M4 分散同期の競合解決に必要）
    assert_ne!(na, nb);
    assert_ne!(nb, nc);
    assert_ne!(na, nc);
}

// ─── remove によるシャットダウン ──────────────────────────────────────────────

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn remove_shuts_down_tenant_and_unregisters() {
    let reg = make_registry();

    let _h = reg.get_or_create("carol").await;
    assert_eq!(reg.len().await, 1);

    reg.remove("carol").await;
    assert_eq!(reg.len().await, 0);
    assert!(reg.is_empty().await);

    // 存在しないユーザーを remove しても panic しない
    reg.remove("nobody").await;
}

// ─── remove 後の再作成 ────────────────────────────────────────────────────────

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn recreate_after_remove_starts_fresh() {
    let reg = make_registry();

    // dave を作ってユニークなタスクを追加
    let dave1 = reg.get_or_create("dave").await;
    dave1
        .dispatch_human("dave", add_task("dave-unique", "old-task"))
        .await
        .expect("dispatch");
    assert_eq!(dave1.snapshot().revision.0, 1);
    assert!(
        dave1
            .snapshot()
            .main_state
            .tasks
            .contains_key("dave-unique")
    );

    // dave を削除して再作成すると初期状態に戻る（dave-unique は存在しない）
    reg.remove("dave").await;
    let dave2 = reg.get_or_create("dave").await;
    assert_eq!(dave2.snapshot().revision.0, 0);
    assert!(
        !dave2
            .snapshot()
            .main_state
            .tasks
            .contains_key("dave-unique")
    );
}

// ─── tenant_ids ───────────────────────────────────────────────────────────────

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn tenant_ids_returns_all_registered_users() {
    let reg = make_registry();

    reg.get_or_create("x").await;
    reg.get_or_create("y").await;
    reg.get_or_create("z").await;

    let mut ids = reg.tenant_ids().await;
    ids.sort();
    assert_eq!(ids, vec!["x", "y", "z"]);
}

// ─── shutdown_all ─────────────────────────────────────────────────────────────

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn shutdown_all_empties_registry() {
    let reg = make_registry();

    reg.get_or_create("p").await;
    reg.get_or_create("q").await;
    assert_eq!(reg.len().await, 2);

    reg.shutdown_all().await;
    assert!(reg.is_empty().await);
}

// ─── get_or_create_with_policy ────────────────────────────────────────────────

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn get_or_create_with_policy_is_idempotent() {
    let reg = make_registry();

    // 低閾値ポリシーで作成
    let policy = RiskPolicy {
        escalate_threshold: 10,
        hard_deny_threshold: Some(20),
        ..RiskPolicy::default()
    };
    let handle = reg.get_or_create_with_policy("eve", policy).await;

    // 2度目の呼び出しは既存ハンドルを返す（policy は無視される）
    let handle2 = reg
        .get_or_create_with_policy("eve", RiskPolicy::default())
        .await;
    handle
        .dispatch_human("eve", add_task("eve-t1", "eve-task"))
        .await
        .expect("eve dispatch");
    assert!(
        handle2.snapshot().main_state.tasks.contains_key("eve-t1"),
        "same store returned on second call"
    );
    assert_eq!(reg.len().await, 1);
}

// ─── テナントごとの RiskPolicy 適用 ─────────────────────────────────────────

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn custom_escalate_threshold_applies_only_to_its_tenant() {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let reg = TenantRegistry::<WorkspaceDomain>::new(auth.clone(), 64);
    let token = agent_token(&auth, "ai-agent");

    // eve だけ閾値 10 → スコア 30 の Reversible 操作は人間承認へエスカレーション
    let strict = RiskPolicy {
        escalate_threshold: 10,
        ..RiskPolicy::default()
    };
    let eve = reg.get_or_create_with_policy("eve", strict).await;
    // alice はデフォルト（閾値 70）→ 同じ操作は ShadowBranch へ隔離されるだけ
    let alice = reg.get_or_create("alice").await;

    let eve_out = dispatch_lock(&eve, token.clone())
        .await
        .expect("eve dispatch");
    assert!(
        matches!(
            eve_out,
            DispatchOutcome::AwaitingApproval { risk_score: 30, .. }
        ),
        "eve's custom policy must escalate, got {eve_out:?}"
    );

    let alice_out = dispatch_lock(&alice, token.clone())
        .await
        .expect("alice dispatch");
    assert!(
        matches!(alice_out, DispatchOutcome::IsolatedInShadow { .. }),
        "alice must keep the default policy, got {alice_out:?}"
    );

    // 既存テナントに別ポリシーを渡しても置き換わらない（冪等性）
    let eve_again = reg
        .get_or_create_with_policy("eve", RiskPolicy::default())
        .await;
    let again_out = dispatch_lock(&eve_again, token)
        .await
        .expect("eve second dispatch");
    assert!(
        matches!(again_out, DispatchOutcome::AwaitingApproval { .. }),
        "eve's original policy must stay in effect, got {again_out:?}"
    );

    // どちらも Main は変更されない
    assert!(!eve.snapshot().main_state.workspace_locked);
    assert!(!alice.snapshot().main_state.workspace_locked);
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn custom_hard_deny_threshold_rejects_only_in_its_tenant() {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let reg = TenantRegistry::<WorkspaceDomain>::new(auth.clone(), 64);
    let token = agent_token(&auth, "ai-agent");

    // mallory は即時拒否閾値 20 → スコア 30 の操作は拒否
    let deny = RiskPolicy {
        hard_deny_threshold: Some(20),
        ..RiskPolicy::default()
    };
    let mallory = reg.get_or_create_with_policy("mallory", deny).await;
    let bob = reg.get_or_create("bob").await;

    let err = dispatch_lock(&mallory, token.clone())
        .await
        .expect_err("mallory's policy must deny");
    assert!(
        matches!(err, StoreError::RiskPolicyDenied { score: 30, .. }),
        "unexpected error: {err:?}"
    );
    let mallory_snap = mallory.snapshot();
    assert_eq!(mallory_snap.shadow_branches.len(), 0);
    assert!(!mallory_snap.main_state.workspace_locked);

    // bob（デフォルト、即時拒否なし）では同じトークン・同じ操作が通る
    let bob_out = dispatch_lock(&bob, token).await.expect("bob dispatch");
    assert!(
        matches!(bob_out, DispatchOutcome::IsolatedInShadow { .. }),
        "bob must keep the default policy, got {bob_out:?}"
    );
    assert_eq!(bob.snapshot().shadow_branches.len(), 1);
}

// ─── 並行 get_or_create の競合安全性 ─────────────────────────────────────────

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn concurrent_get_or_create_does_not_duplicate_tenant() {
    let reg = Arc::new(make_registry());
    // 10 並行タスクが同じ user_id で get_or_create を呼ぶ
    let tasks: Vec<_> = (0..10)
        .map(|_| {
            let r = reg.clone();
            tokio::spawn(async move { r.get_or_create("frank").await })
        })
        .collect();

    let mut handles = Vec::with_capacity(tasks.len());
    for task in tasks {
        handles.push(task.await.expect("task panicked"));
    }
    assert_eq!(reg.len().await, 1, "exactly one tenant created");

    // 1つのハンドル経由の変更が全ハンドルから見える（同一ストア）
    handles[0]
        .dispatch_human("frank", add_task("frank-t1", "frank-task"))
        .await
        .expect("frank dispatch");
    for h in &handles {
        assert!(h.snapshot().main_state.tasks.contains_key("frank-t1"));
    }
}
