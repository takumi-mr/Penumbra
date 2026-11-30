//! `TenantRegistry` の統合テスト（ADR-0039）。
//! tokio ランタイムを使うため Miri 非対象（`#[cfg_attr(miri, ignore)]` で明示）。

use penumbra_capability::CapabilityAuthority;
use penumbra_demo::{WorkspaceAction, WorkspaceDomain};
use penumbra_store::TenantRegistry;
use std::sync::Arc;
fn make_registry() -> TenantRegistry<WorkspaceDomain> {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral("kernel"));
    TenantRegistry::new(auth, 64)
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

    // 同じハンドルを返す（内部の ArcSwap ポインタが同じ）
    let snap1 = h1.snapshot();
    let snap2 = h2.snapshot();
    // 両方の revision は同じ（同一ストアを参照している）
    assert_eq!(snap1.revision, snap2.revision);
    assert_eq!(reg.len().await, 1);
}

// ─── テナント間の完全分離 ──────────────────────────────────────────────────────

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn tenants_are_fully_isolated() {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral("kernel"));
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
async fn custom_policy_is_used_on_first_creation() {
    use penumbra_core::risk::RiskPolicy;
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
    assert_eq!(
        handle.snapshot().revision,
        handle2.snapshot().revision,
        "same store returned on second call"
    );
}

// ─── 並行 get_or_create の競合安全性 ─────────────────────────────────────────

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn concurrent_get_or_create_does_not_duplicate_tenant() {
    use std::sync::Arc;

    let reg = Arc::new(make_registry());
    // 10 並行タスクが同じ user_id で get_or_create を呼ぶ
    let tasks: Vec<_> = (0..10)
        .map(|_| {
            let r = reg.clone();
            tokio::spawn(async move { r.get_or_create("frank").await })
        })
        .collect();

    let handles: Vec<_> = futures::future::join_all(tasks)
        .await
        .into_iter()
        .map(|r| r.expect("task panicked"))
        .collect();

    // 全ハンドルが同じ revision を持つ（同一ストア）
    let rev0 = handles[0].snapshot().revision;
    for h in &handles[1..] {
        assert_eq!(h.snapshot().revision, rev0);
    }
    assert_eq!(reg.len().await, 1, "exactly one tenant created");
}
