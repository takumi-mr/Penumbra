//! `OsCoreStore` / `McpRouter` / `WasmSandboxEngine` の異常系・境界条件の統合テスト。
//! tokio マルチスレッドランタイムおよび Cranelift JIT を使用するため Miri では実行しない。

use penumbra_capability::CapabilityToken;
use penumbra_capability::{CapabilityAuthority, CapabilityManifest, SideEffectLevel};
use penumbra_core::EffectId;
use penumbra_core::core_types::Revision;
use penumbra_core::runtime_model::{BranchId, DispatchOutcome, Origin, StoreError, StoreEvent};
use penumbra_demo::{WorkspaceAction, WorkspaceDomain};
use penumbra_mcp::{JsonRpcRequest, JsonRpcResponse, McpRouter};
use penumbra_store::{OsCoreStore, StoreHandle};
use penumbra_wasm::sandbox::{
    GuestRunConfig, HOST_RC_GUARD_FAILED, HOST_RC_INTERNAL_ERROR, HOST_RC_MEMORY_OOB, HOST_RC_OK,
    HOST_RC_PARSE_ERROR, WasmRunReport, WasmSandboxEngine, WasmSandboxError,
};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio::time::{Duration, timeout};

type Store = StoreHandle<WorkspaceDomain>;

fn manifest(subject: &str, max_side_effect: SideEffectLevel) -> CapabilityManifest {
    CapabilityManifest {
        task_name: "Edge Case Test".to_string(),
        justification: "exercise error paths".to_string(),
        requested_subject: subject.to_string(),
        requested_actions: ["*"].into_iter().map(String::from).collect(),
        resource_prefix: "/workspace".to_string(),
        max_side_effect,
        ttl_ms: 60_000,
        max_effect_budget: 50,
    }
}

fn boot(subject: &str) -> (Store, JoinHandle<()>, CapabilityToken) {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let (store, handle) = OsCoreStore::<WorkspaceDomain>::spawn(auth.clone(), 1, 16);
    let token = auth.approve_manifest(&manifest(subject, SideEffectLevel::Irreversible));
    (store, handle, token)
}

async fn teardown(store: Store, handle: JoinHandle<()>) {
    store.shutdown().await;
    let _ = handle.await;
}

async fn wait_for<F>(events: &mut broadcast::Receiver<StoreEvent>, mut pred: F) -> StoreEvent
where
    F: FnMut(&StoreEvent) -> bool,
{
    timeout(Duration::from_secs(2), async {
        loop {
            match events.recv().await {
                Ok(ev) if pred(&ev) => return ev,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => panic!("event channel closed"),
            }
        }
    })
    .await
    .expect("expected store event within timeout")
}

fn set_note(note: &str) -> WorkspaceAction {
    WorkspaceAction::SetReleaseNote {
        note: note.to_string(),
    }
}

fn publish(version: &str) -> WorkspaceAction {
    WorkspaceAction::PublishRelease {
        version: version.to_string(),
        target_endpoint: "https://edge.local".to_string(),
    }
}

// ---------------------------------------------------------------------------
// OsCoreStore
// ---------------------------------------------------------------------------

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime unsupported under Miri")]
async fn read_only_actions_do_not_mutate_state_or_create_branches() {
    let (store, handle, token) = boot("ai-ro");
    assert!(format!("{store:?}").contains("workspace"));

    // 人間の ReadOnly
    let out = store
        .dispatch_human("human", WorkspaceAction::InspectSummary {})
        .await
        .unwrap();
    let DispatchOutcome::ReadOnly { revision, value } = out else {
        panic!("expected ReadOnly, got {out:?}");
    };
    assert_eq!(revision, Revision(0));
    assert_eq!(value["computed"]["total_tasks"], 1);

    // AI の ReadOnly（Main 参照）は ShadowBranch を作らない
    let out = store
        .dispatch_agent(
            "ai-ro",
            token.clone(),
            None,
            WorkspaceAction::InspectSummary {},
        )
        .await
        .unwrap();
    assert!(matches!(out, DispatchOutcome::ReadOnly { .. }));
    assert!(store.snapshot().shadow_branches.is_empty());

    // AI の ReadOnly（ShadowBranch 参照）は draft 状態を読む
    let DispatchOutcome::IsolatedInShadow { branch_id, .. } = store
        .dispatch_agent("ai-ro", token.clone(), None, set_note("draft"))
        .await
        .unwrap()
    else {
        panic!("expected IsolatedInShadow");
    };
    let out = store
        .dispatch_agent(
            "ai-ro",
            token,
            Some(branch_id),
            WorkspaceAction::InspectSummary {},
        )
        .await
        .unwrap();
    let DispatchOutcome::ReadOnly { value, .. } = out else {
        panic!("expected ReadOnly");
    };
    assert_eq!(value["release_note"], "draft");
    assert_eq!(store.snapshot().main_state.release_note, "");

    teardown(store, handle).await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime unsupported under Miri")]
async fn agent_errors_for_unknown_branch_guard_failure_and_capability_denial() {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let (store, handle) = OsCoreStore::<WorkspaceDomain>::spawn(auth.clone(), 1, 16);
    let token = auth.approve_manifest(&manifest("ai-err", SideEffectLevel::Irreversible));

    // 存在しないブランチ
    let missing = BranchId::random(&penumbra_hal::env::OsEntropy);
    let err = store
        .dispatch_agent("ai-err", token.clone(), Some(missing), set_note("x"))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::BranchNotFound(id) if id == missing));

    // guard 違反（存在しないタスクのトグル）
    let err = store
        .dispatch_agent(
            "ai-err",
            token.clone(),
            None,
            WorkspaceAction::ToggleTask {
                id: "T-404".to_string(),
                completed: true,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::GuardFailed(ref r) if r.contains("T-404")));

    // サブジェクト不一致は Capability 拒否
    let err = store
        .dispatch_agent("impostor", token, None, set_note("x"))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::CapabilityDenied(_)));

    // 別オーソリティが発行したトークンも拒否
    let foreign = CapabilityAuthority::new_ephemeral("kernel", penumbra_hal::env::system())
        .approve_manifest(&manifest("ai-err", SideEffectLevel::Irreversible));
    let err = store
        .dispatch_agent("ai-err", foreign, None, set_note("x"))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::CapabilityDenied(_)));

    // 人間操作の guard 違反
    let err = store
        .dispatch_human("human", publish("0.0.1"))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::GuardFailed(_)));

    assert!(store.snapshot().shadow_branches.is_empty());
    teardown(store, handle).await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime unsupported under Miri")]
async fn agent_effect_budget_is_enforced_across_calls() {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let (store, handle) = OsCoreStore::<WorkspaceDomain>::spawn(auth.clone(), 1, 16);
    let mut m = manifest("ai-budget", SideEffectLevel::Reversible);
    m.max_effect_budget = 2;
    let token = auth.approve_manifest(&m);

    let mut branch = None;
    for i in 0..2 {
        let out = store
            .dispatch_agent(
                "ai-budget",
                token.clone(),
                branch,
                set_note(&format!("n{i}")),
            )
            .await
            .unwrap();
        if let DispatchOutcome::IsolatedInShadow { branch_id, .. } = out {
            branch = Some(branch_id);
        }
    }
    let err = store
        .dispatch_agent("ai-budget", token, branch, set_note("over"))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::CapabilityDenied(_)));

    teardown(store, handle).await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime unsupported under Miri")]
async fn reject_and_approve_unknown_branch_report_not_found() {
    let (store, handle, _token) = boot("ai-x");
    let ghost = BranchId::random(&penumbra_hal::env::OsEntropy);
    assert!(matches!(
        store.reject_branch("human", ghost).await,
        Err(StoreError::BranchNotFound(id)) if id == ghost
    ));
    assert!(matches!(
        store.approve_branch("human", ghost, None).await,
        Err(StoreError::BranchNotFound(id)) if id == ghost
    ));
    teardown(store, handle).await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime unsupported under Miri")]
async fn approve_checks_expected_base_revision() {
    let (store, handle, token) = boot("ai-rev");
    let mut events = store.subscribe_events();

    let DispatchOutcome::IsolatedInShadow {
        branch_id,
        base_revision,
        ..
    } = store
        .dispatch_agent("ai-rev", token, None, set_note("reviewed"))
        .await
        .unwrap()
    else {
        panic!("expected IsolatedInShadow");
    };

    // 期待リビジョン不一致は ConflictError でブランチは残る
    let err = store
        .approve_branch("human", branch_id, Some(Revision(99)))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::ConflictError(_)));
    assert!(store.snapshot().shadow_branches.contains_key(&branch_id));

    // 一致すれば Reversible のみのブランチは Effect なしでコミットされる
    let out = store
        .approve_branch("human", branch_id, Some(base_revision))
        .await
        .unwrap();
    assert!(matches!(
        out,
        DispatchOutcome::Approved {
            dispatched_effect: None,
            ..
        }
    ));
    let snap = store.snapshot();
    assert_eq!(snap.main_state.release_note, "reviewed");
    assert_eq!(snap.revision, Revision(1));
    assert!(snap.shadow_branches.is_empty());

    wait_for(&mut events, |e| {
        matches!(e, StoreEvent::BranchApproved { branch_id: b, dispatched_effect: None, .. } if *b == branch_id)
    })
    .await;

    teardown(store, handle).await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime unsupported under Miri")]
async fn human_irreversible_action_runs_effect_and_can_be_cancelled() {
    let (store, handle, _token) = boot("ai-c");
    let mut events = store.subscribe_events();
    store
        .dispatch_human("human", set_note("hotfix"))
        .await
        .unwrap();

    // 人間による Irreversible 操作は Main へ即時コミットされ Effect が起動する
    let out = store
        .dispatch_human("human", publish("1.0.1"))
        .await
        .unwrap();
    let DispatchOutcome::CommittedToMain {
        dispatched_effect: Some(effect_id),
        ..
    } = out
    else {
        panic!("expected CommittedToMain with effect, got {out:?}");
    };

    // 実行中 Effect をキャンセル -> was_running = true, EffectFailed が通知される
    let cancelled = store.cancel_effect(effect_id).await.unwrap();
    assert!(matches!(
        cancelled,
        DispatchOutcome::EffectCancelled {
            was_running: true,
            ..
        }
    ));
    let ev = wait_for(
        &mut events,
        |e| matches!(e, StoreEvent::EffectFailed { effect_id: id, .. } if *id == effect_id),
    )
    .await;
    if let StoreEvent::EffectFailed { error, .. } = ev {
        assert!(error.contains("cancelled"));
    }
    assert!(store.snapshot().main_state.published_releases.is_empty());

    // 同じ Effect の再キャンセル、未知の Effect は was_running = false
    for id in [effect_id, EffectId::random(&penumbra_hal::env::OsEntropy)] {
        assert!(matches!(
            store.cancel_effect(id).await.unwrap(),
            DispatchOutcome::EffectCancelled {
                was_running: false,
                ..
            }
        ));
    }

    teardown(store, handle).await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime unsupported under Miri")]
async fn system_origin_is_applied_directly_to_main() {
    let (store, handle, _token) = boot("ai-s");
    let out = store
        .dispatch(Origin::System, set_note("from system"))
        .await
        .unwrap();
    assert!(matches!(out, DispatchOutcome::CommittedToMain { .. }));
    assert_eq!(store.snapshot().main_state.release_note, "from system");
    teardown(store, handle).await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime unsupported under Miri")]
async fn auto_rebase_discards_branch_when_replayed_action_guard_breaks() {
    let (store, handle, token) = boot("ai-r");
    let mut events = store.subscribe_events();

    let DispatchOutcome::IsolatedInShadow { branch_id, .. } = store
        .dispatch_agent("ai-r", token, None, set_note("ai draft"))
        .await
        .unwrap()
    else {
        panic!("expected IsolatedInShadow");
    };

    // 人間がワークスペースをロック -> AI の SetReleaseNote のリプレイが guard 違反
    store
        .dispatch_human("human", WorkspaceAction::SetWorkspaceLock { locked: true })
        .await
        .unwrap();

    assert!(!store.snapshot().shadow_branches.contains_key(&branch_id));
    let ev = wait_for(
        &mut events,
        |e| matches!(e, StoreEvent::BranchConflicted { branch_id: b, .. } if *b == branch_id),
    )
    .await;
    if let StoreEvent::BranchConflicted { reason, .. } = ev {
        assert!(reason.contains("replay"), "{reason}");
        assert!(reason.contains("workspace.set_release_note"), "{reason}");
    }
    teardown(store, handle).await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime unsupported under Miri")]
async fn shutdown_cancels_running_effects_and_closes_handle() {
    let (store, handle, token) = boot("ai-sd");
    store
        .dispatch_human("human", set_note("final"))
        .await
        .unwrap();
    store
        .dispatch_human("human", publish("2.0.0"))
        .await
        .unwrap();

    store.shutdown().await;
    timeout(Duration::from_secs(2), handle)
        .await
        .expect("event loop must stop")
        .expect("event loop must not panic");

    // シャットダウン後はすべての操作が StoreClosed
    assert!(matches!(
        store.dispatch_human("human", set_note("late")).await,
        Err(StoreError::StoreClosed)
    ));
    assert!(matches!(
        store
            .dispatch_agent("ai-sd", token, None, set_note("late"))
            .await,
        Err(StoreError::StoreClosed)
    ));
    assert!(matches!(
        store
            .approve_branch(
                "human",
                BranchId::random(&penumbra_hal::env::OsEntropy),
                None
            )
            .await,
        Err(StoreError::StoreClosed)
    ));
    assert!(matches!(
        store
            .reject_branch("human", BranchId::random(&penumbra_hal::env::OsEntropy))
            .await,
        Err(StoreError::StoreClosed)
    ));
    assert!(matches!(
        store
            .cancel_effect(EffectId::random(&penumbra_hal::env::OsEntropy))
            .await,
        Err(StoreError::StoreClosed)
    ));
    // Effect は完了前にキャンセルされたため Main に反映されない
    assert!(store.snapshot().main_state.published_releases.is_empty());
}

// ---------------------------------------------------------------------------
// McpRouter
// ---------------------------------------------------------------------------

struct RouterHarness {
    router: McpRouter<WorkspaceDomain>,
    token: CapabilityToken,
    branch: Option<BranchId>,
    next_id: i64,
}

impl RouterHarness {
    async fn call(&mut self, method: &str, params: Value) -> JsonRpcResponse {
        self.next_id += 1;
        self.router
            .handle_request(
                "mcp-edge",
                &self.token,
                &mut self.branch,
                JsonRpcRequest {
                    jsonrpc: "2.0".to_string(),
                    id: json!(self.next_id),
                    method: method.to_string(),
                    params,
                },
            )
            .await
    }

    async fn ok(&mut self, method: &str, params: Value) -> Value {
        let resp = self.call(method, params).await;
        assert!(resp.error.is_none(), "unexpected error: {:?}", resp.error);
        assert_eq!(resp.jsonrpc, "2.0");
        resp.result.expect("result must be present")
    }

    async fn err(&mut self, method: &str, params: Value) -> (i32, String) {
        let resp = self.call(method, params).await;
        assert!(resp.result.is_none());
        let e = resp.error.expect("error must be present");
        (e.code, e.message)
    }
}

fn structured(result: &Value) -> &Value {
    assert_eq!(result["isError"], false);
    &result["structuredContent"]
}

fn resource_body(result: &Value) -> Value {
    let text = result["contents"][0]["text"]
        .as_str()
        .expect("resource contents must carry text");
    serde_json::from_str(text).expect("resource text must be valid JSON")
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime unsupported under Miri")]
async fn mcp_router_protocol_methods_and_error_codes() {
    let (store, handle, token) = boot("mcp-edge");
    let router = McpRouter::new(store.clone());
    assert!(format!("{:?}", router.clone()).contains("workspace"));
    let mut h = RouterHarness {
        router,
        token,
        branch: None,
        next_id: 0,
    };

    // initialize
    let init = h.ok("initialize", json!({})).await;
    assert_eq!(init["protocolVersion"], "2024-11-05");
    assert_eq!(init["serverInfo"]["name"], "penumbra-os-mcp/workspace");

    // resources/list
    let res = h.ok("resources/list", json!({})).await;
    let uris: Vec<&str> = res["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["uri"].as_str().unwrap())
        .collect();
    assert_eq!(
        uris,
        vec![
            "penumbra://workspace/state/main",
            "penumbra://workspace/state/shadow",
            "penumbra://workspace/view/ir",
        ]
    );

    // resources/read: main / shadow(None) / view ir
    let main = resource_body(
        &h.ok(
            "resources/read",
            json!({ "uri": "penumbra://workspace/state/main" }),
        )
        .await,
    );
    assert_eq!(main["revision"], 0);
    assert_eq!(main["computed"]["total_tasks"], 1);
    let shadow = resource_body(
        &h.ok(
            "resources/read",
            json!({ "uri": "penumbra://workspace/state/shadow" }),
        )
        .await,
    );
    assert!(shadow["shadow"].is_null());
    let view = resource_body(
        &h.ok(
            "resources/read",
            json!({ "uri": "penumbra://workspace/view/ir" }),
        )
        .await,
    );
    assert_eq!(view["id"], "root:workspace");

    // エラーコード群
    assert_eq!(h.err("resources/read", json!({})).await.0, -32602);
    let (code, msg) = h
        .err("resources/read", json!({ "uri": "penumbra://other/x" }))
        .await;
    assert_eq!(code, -32004);
    assert!(msg.contains("penumbra://other/x"));
    assert_eq!(h.err("tools/call", json!({})).await.0, -32602);
    let (code, msg) = h
        .err(
            "tools/call",
            json!({ "name": "workspace.nope", "arguments": {} }),
        )
        .await;
    assert_eq!(code, -32602);
    assert!(msg.contains("unknown workspace tool"));
    let (code, msg) = h
        .err(
            "tools/call",
            json!({ "name": "workspace.set_release_note" }),
        )
        .await;
    assert_eq!(code, -32602, "missing arguments defaults to {{}}");
    assert!(msg.contains("note"));
    let (code, msg) = h.err("prompts/list", json!({})).await;
    assert_eq!(code, -32601);
    assert!(msg.contains("prompts/list"));

    // エラーレスポンスのシリアライズでは result が省略される
    let resp = h.call("bogus", json!(null)).await;
    let wire = serde_json::to_value(&resp).unwrap();
    assert!(wire.get("result").is_none());
    assert_eq!(wire["error"]["code"], -32601);
    assert!(wire["error"].get("data").is_none());

    teardown(store, handle).await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime unsupported under Miri")]
async fn mcp_router_meta_tools_reflect_shadow_branch_and_approval_gate() {
    let (store, handle, token) = boot("mcp-edge");
    let mut h = RouterHarness {
        router: McpRouter::new(store.clone()),
        token,
        branch: None,
        next_id: 0,
    };

    // ブランチ無しのメタツール
    let diff = h
        .ok("tools/call", json!({ "name": "os.get_branch_diff" }))
        .await;
    assert!(structured(&diff)["branch_id"].is_null());
    let inspect = h
        .ok("tools/call", json!({ "name": "os.inspect_state" }))
        .await;
    let payload = structured(&inspect);
    assert_eq!(payload["domain"], "workspace");
    assert!(payload["shadow_branch"].is_null());
    // content[0].text は structuredContent と同一 JSON
    let text: Value =
        serde_json::from_str(inspect["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(&text, payload);

    // ReadOnly ドメインツールはブランチを作らない
    let ro = h
        .ok(
            "tools/call",
            json!({ "name": "workspace.inspect_summary", "arguments": {} }),
        )
        .await;
    assert!(structured(&ro).get("ReadOnly").is_some());
    assert!(h.branch.is_none());

    // Reversible -> ShadowBranch
    h.ok(
        "tools/call",
        json!({ "name": "workspace.set_release_note", "arguments": { "note": "mcp" } }),
    )
    .await;
    let bid = h.branch.expect("branch must be tracked");

    let inspect = h
        .ok(
            "tools/call",
            json!({ "name": "os.inspect_state", "arguments": { "include_shadow": true } }),
        )
        .await;
    let shadow = &structured(&inspect)["shadow_branch"];
    assert_eq!(shadow["draft_state"]["release_note"], "mcp");
    assert_eq!(shadow["status"], "Active");
    let hidden = h
        .ok(
            "tools/call",
            json!({ "name": "os.inspect_state", "arguments": { "include_shadow": false } }),
        )
        .await;
    assert!(structured(&hidden)["shadow_branch"].is_null());

    let shadow_res = resource_body(
        &h.ok(
            "resources/read",
            json!({ "uri": "penumbra://workspace/state/shadow" }),
        )
        .await,
    );
    assert_eq!(shadow_res["shadow"]["draft_state"]["release_note"], "mcp");

    // Irreversible -> 承認待ち。get_branch_diff に awaiting_approval が載る
    h.ok(
        "tools/call",
        json!({
            "name": "workspace.publish_release",
            "arguments": { "version": "5.0.0", "target_endpoint": "https://cdn" }
        }),
    )
    .await;
    assert_eq!(h.branch, Some(bid));
    let diff = h
        .ok("tools/call", json!({ "name": "os.get_branch_diff" }))
        .await;
    let d = structured(&diff);
    assert_eq!(d["status"], "AwaitingApproval");
    // 基本スコア 85 は動的リスク評価（未知宛先など）で引き上げられることはあっても下がらない
    let risk = d["awaiting_approval"]["risk_score"]
        .as_u64()
        .expect("risk_score must be a number");
    assert!(risk >= 85, "risk_score = {risk}");
    assert_eq!(
        d["diff"]["entries"][0]["path"], "/workspace/release_note",
        "diff must contain the release note change"
    );

    // Secure Chrome は View IR の最後尾に配置される
    let view = resource_body(
        &h.ok(
            "resources/read",
            json!({ "uri": "penumbra://workspace/view/ir" }),
        )
        .await,
    );
    let children = view["children"].as_array().unwrap();
    assert_eq!(children.last().unwrap()["layer_tag"], 2);

    // 凍結ブランチへの追加操作はストアエラー (-32001)
    let (code, msg) = h
        .err(
            "tools/call",
            json!({ "name": "workspace.set_release_note", "arguments": { "note": "sneak" } }),
        )
        .await;
    assert_eq!(code, -32001);
    assert!(msg.contains("frozen"));

    teardown(store, handle).await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime unsupported under Miri")]
async fn mcp_router_reports_capability_denial_as_store_error() {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let (store, handle) = OsCoreStore::<WorkspaceDomain>::spawn(auth.clone(), 1, 16);
    let read_only = auth.approve_manifest(&manifest("mcp-edge", SideEffectLevel::ReadOnly));
    let mut h = RouterHarness {
        router: McpRouter::new(store.clone()),
        token: read_only,
        branch: None,
        next_id: 0,
    };

    // ReadOnly トークンでは tools/list に変更系ツールが出ない
    let list = h.ok("tools/list", json!({})).await;
    let names: Vec<&str> = list["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec![
            "os.inspect_state",
            "os.get_branch_diff",
            "workspace.inspect_summary"
        ]
    );

    // 直接呼び出しても Capability で拒否される
    let (code, msg) = h
        .err(
            "tools/call",
            json!({ "name": "workspace.set_release_note", "arguments": { "note": "x" } }),
        )
        .await;
    assert_eq!(code, -32001);
    assert!(msg.contains("capability"));
    assert!(h.branch.is_none());

    teardown(store, handle).await;
}

// ---------------------------------------------------------------------------
// WasmSandboxEngine: ホスト関数ゲートウェイの境界検証
// ---------------------------------------------------------------------------

const CMD_BAD_JSON: &str = "not json";
const CMD_UNKNOWN_TOOL: &str = r#"{"tool":"workspace.unknown","args":{}}"#;
const CMD_GUARD_FAIL: &str =
    r#"{"tool":"workspace.toggle_task","args":{"id":"T-missing","completed":true}}"#;
const CMD_SET_NOTE: &str = r#"{"tool":"workspace.set_release_note","args":{"note":"wasm"}}"#;
const CMD_INSPECT: &str = r#"{"tool":"workspace.inspect_summary"}"#;

fn wat_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// 各エントリ関数が1つの境界条件を検証するゲストモジュール。
fn edge_guest_wat() -> String {
    format!(
        r#"
        (module
            (import "os_mcp" "dispatch_action" (func $dispatch (param i32 i32) (result i32)))
            (import "os_mcp" "read_state" (func $read_state (param i32 i32) (result i32)))
            (import "os_mcp" "read_last_response" (func $read_last (param i32 i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "{bad}")
            (data (i32.const 100) "{unknown}")
            (data (i32.const 200) "{guard}")
            (data (i32.const 400) "{note}")
            (data (i32.const 600) "{inspect}")

            (func (export "neg_ptr") (result i32)
                (call $dispatch (i32.const -1) (i32.const 4)))
            (func (export "past_end") (result i32)
                (call $dispatch (i32.const 65530) (i32.const 100)))
            (func (export "bad_json") (result i32)
                (call $dispatch (i32.const 0) (i32.const {bad_len})))
            (func (export "unknown_tool") (result i32)
                (call $dispatch (i32.const 100) (i32.const {unknown_len})))
            (func (export "guard_fail") (result i32)
                (call $dispatch (i32.const 200) (i32.const {guard_len})))
            (func (export "set_note") (result i32)
                (call $dispatch (i32.const 400) (i32.const {note_len})))
            (func (export "inspect") (result i32)
                (call $dispatch (i32.const 600) (i32.const {inspect_len})))

            (func (export "read_state_neg") (result i32)
                (call $read_state (i32.const -1) (i32.const 0)))
            (func (export "read_state_small") (result i32)
                (call $read_state (i32.const 1000) (i32.const 4)))
            (func (export "read_state_oob") (result i32)
                (call $read_state (i32.const 65535) (i32.const 1000000)))
            (func (export "read_state_after_note") (result i32)
                (drop (call $dispatch (i32.const 400) (i32.const {note_len})))
                (call $read_state (i32.const 1000) (i32.const 16384)))

            (func (export "last_neg") (result i32)
                (call $read_last (i32.const -1) (i32.const 0)))
            (func (export "last_small") (result i32)
                (drop (call $dispatch (i32.const 0) (i32.const {bad_len})))
                (call $read_last (i32.const 1000) (i32.const 2)))
            (func (export "last_oob") (result i32)
                (drop (call $dispatch (i32.const 0) (i32.const {bad_len})))
                (call $read_last (i32.const 65535) (i32.const 4096)))
            (func (export "last_ok") (result i32)
                (drop (call $dispatch (i32.const 400) (i32.const {note_len})))
                (call $read_last (i32.const 1000) (i32.const 16384)))

            (func (export "trap") (result i32)
                unreachable)
            (func (export "wrong_sig") (param i32) (result i32)
                (local.get 0))
        )
        "#,
        bad = wat_escape(CMD_BAD_JSON),
        unknown = wat_escape(CMD_UNKNOWN_TOOL),
        guard = wat_escape(CMD_GUARD_FAIL),
        note = wat_escape(CMD_SET_NOTE),
        inspect = wat_escape(CMD_INSPECT),
        bad_len = CMD_BAD_JSON.len(),
        unknown_len = CMD_UNKNOWN_TOOL.len(),
        guard_len = CMD_GUARD_FAIL.len(),
        note_len = CMD_SET_NOTE.len(),
        inspect_len = CMD_INSPECT.len(),
    )
}

/// メモリをエクスポートしないゲスト（ホスト関数はメモリへアクセスできない）。
const NO_MEMORY_WAT: &str = r#"
    (module
        (import "os_mcp" "dispatch_action" (func $dispatch (param i32 i32) (result i32)))
        (import "os_mcp" "read_state" (func $read_state (param i32 i32) (result i32)))
        (import "os_mcp" "read_last_response" (func $read_last (param i32 i32) (result i32)))
        (func (export "dispatch") (result i32)
            (call $dispatch (i32.const 0) (i32.const 1)))
        (func (export "read_state") (result i32)
            (call $read_state (i32.const 0) (i32.const 1000000)))
        (func (export "read_last") (result i32)
            (call $read_last (i32.const 0) (i32.const 0)))
    )
"#;

struct WasmHarness {
    sandbox: WasmSandboxEngine,
    store: Store,
    token: CapabilityToken,
}

impl WasmHarness {
    async fn run(
        &self,
        module: &wasmtime::Module,
        entry: &str,
        initial_branch: Option<BranchId>,
    ) -> Result<WasmRunReport, WasmSandboxError> {
        self.sandbox
            .run_guest(
                module.clone(),
                GuestRunConfig {
                    fuel_limit: 1_000_000,
                    agent_id: "wasm-edge".to_string(),
                    bound_token: self.token.clone(),
                    initial_branch,
                    entry_fn: entry.to_string(),
                },
                self.store.clone(),
            )
            .await
    }

    async fn rc(&self, module: &wasmtime::Module, entry: &str) -> WasmRunReport {
        self.run(module, entry, None)
            .await
            .unwrap_or_else(|e| panic!("entry '{entry}' failed: {e}"))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn wasm_host_functions_reject_out_of_bounds_and_malformed_input() {
    let (store, handle, token) = boot("wasm-edge");
    let h = WasmHarness {
        sandbox: WasmSandboxEngine::new().unwrap(),
        store: store.clone(),
        token,
    };
    assert!(format!("{:?}", h.sandbox).contains("WasmSandboxEngine"));
    let module = h.sandbox.compile(edge_guest_wat().as_bytes()).unwrap();

    // メモリ境界違反
    for entry in [
        "neg_ptr",
        "past_end",
        "read_state_neg",
        "read_state_oob",
        "last_neg",
        "last_oob",
    ] {
        assert_eq!(
            h.rc(&module, entry).await.return_code,
            HOST_RC_MEMORY_OOB,
            "entry {entry}"
        );
    }

    // 不正 JSON・未知ツールはパースエラー（ディスパッチされない）
    for entry in ["bad_json", "unknown_tool"] {
        let rep = h.rc(&module, entry).await;
        assert_eq!(rep.return_code, HOST_RC_PARSE_ERROR, "entry {entry}");
        assert_eq!(rep.dispatched_count, 0);
        let err = rep.last_response_json.unwrap()["error"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            err.contains("invalid json") || err.contains("parse_mcp_call"),
            "{err}"
        );
    }

    // guard 違反
    let rep = h.rc(&module, "guard_fail").await;
    assert_eq!(rep.return_code, HOST_RC_GUARD_FAILED);
    assert_eq!(rep.dispatched_count, 1);
    assert!(rep.active_branch.is_none());

    // 存在しないブランチからの開始はストア内部エラー
    let rep = h
        .run(
            &module,
            "set_note",
            Some(BranchId::random(&penumbra_hal::env::OsEntropy)),
        )
        .await
        .unwrap();
    assert_eq!(rep.return_code, HOST_RC_INTERNAL_ERROR);

    // ReadOnly は OK でブランチを作らない
    let rep = h.rc(&module, "inspect").await;
    assert_eq!(rep.return_code, HOST_RC_OK);
    assert!(rep.active_branch.is_none());
    assert!(rep.last_response_json.unwrap().get("ReadOnly").is_some());

    // 出力バッファ不足は必要バイト数を負値で返す
    let rep = h.rc(&module, "read_state_small").await;
    assert!(rep.return_code < -4, "rc = {}", rep.return_code);
    let rep = h.rc(&module, "last_small").await;
    assert!(rep.return_code < -2, "rc = {}", rep.return_code);

    // ShadowBranch 作成後の read_state / read_last_response は書込みバイト数を返す
    let rep = h.rc(&module, "read_state_after_note").await;
    assert!(rep.return_code > 0);
    assert!(rep.active_branch.is_some());
    let rep = h.rc(&module, "last_ok").await;
    assert!(rep.return_code > 0);
    assert!(
        rep.last_response_json
            .unwrap()
            .get("IsolatedInShadow")
            .is_some()
    );

    // 何も呼ばなければ last_response_json は None
    let rep = h.rc(&module, "read_state_neg").await;
    assert!(rep.last_response_json.is_none());
    assert_eq!(rep.dispatched_count, 0);

    // Main は一切変更されていない
    assert_eq!(store.snapshot().main_state.release_note, "");

    teardown(store, handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn wasm_guest_without_exported_memory_cannot_exchange_data() {
    let (store, handle, token) = boot("wasm-edge");
    let h = WasmHarness {
        sandbox: WasmSandboxEngine::new().unwrap(),
        store: store.clone(),
        token,
    };
    let module = h.sandbox.compile(NO_MEMORY_WAT.as_bytes()).unwrap();
    for entry in ["dispatch", "read_state", "read_last"] {
        assert_eq!(
            h.rc(&module, entry).await.return_code,
            HOST_RC_MEMORY_OOB,
            "entry {entry}"
        );
    }
    teardown(store, handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn wasm_compile_entry_and_trap_errors() {
    let (store, handle, token) = boot("wasm-edge");
    let h = WasmHarness {
        sandbox: WasmSandboxEngine::new().unwrap(),
        store: store.clone(),
        token,
    };

    let garbage = b"(module (func $broken";
    assert!(matches!(
        h.sandbox.compile(garbage),
        Err(WasmSandboxError::CompileFailed(_))
    ));
    assert!(matches!(
        h.sandbox.precompile(garbage),
        Err(WasmSandboxError::CompileFailed(_))
    ));

    let module = h.sandbox.compile(edge_guest_wat().as_bytes()).unwrap();
    for entry in ["does_not_exist", "wrong_sig"] {
        assert!(matches!(
            h.run(&module, entry, None).await,
            Err(WasmSandboxError::EntryNotFound(ref name)) if name == entry
        ));
    }
    let err = h.run(&module, "trap", None).await.unwrap_err();
    assert!(matches!(err, WasmSandboxError::Trap(_)), "{err}");

    // 未解決のインポートを持つモジュールはインスタンス化に失敗する
    let unresolved = h
        .sandbox
        .compile(br#"(module (import "evil" "syscall" (func)) (func (export "run") (result i32) (i32.const 0)))"#)
        .unwrap();
    assert!(matches!(
        h.run(&unresolved, "run", None).await,
        Err(WasmSandboxError::InstantiateFailed(_))
    ));

    teardown(store, handle).await;
}
