use penumbra_capability::attestation::{ApprovalSigner, DeviceRegistry};
use penumbra_capability::{CapabilityAuthority, CapabilityManifest, Caveat, SideEffectLevel};
use penumbra_compositor::frame_snapshot::{FrameSignature, SnapshotTolerance};
use penumbra_compositor::gpu_compositor::{CompositorError, GpuCompositor};
use penumbra_console::{ApprovalConsole, ApprovalConsoleServer};
use penumbra_core::core_types::{
    ActionMeta, DiffEntry, DiffKind, McpToolSpec, StateDiff, StateDomain, TransitionOutput,
    ViewNodeIr,
};
use penumbra_core::risk::{RiskFactor, RiskPolicy};
use penumbra_core::runtime_model::{DispatchOutcome, StoreError, StoreEvent};
use penumbra_demo::{WorkspaceAction, WorkspaceDomain};
use penumbra_hal::signer::SoftwareSigner;
use penumbra_mcp::{JsonRpcRequest, McpRouter};
use penumbra_scene::layout_engine::RetainedLayoutEngine;
use penumbra_scene::scene_ir::{QUAD_FLAG_HATCH_PATTERN, QUAD_INSTANCE_BYTE_SIZE, SceneIrBuilder};
use penumbra_shell::{MiniAppCommand, MiniAppRuntime};
use penumbra_store::EffectExecutor;
use penumbra_store::{OsCoreStore, StoreConfig};
use penumbra_wasm::sandbox::{
    GuestRunConfig, HOST_RC_AWAITING_APPROVAL, HOST_RC_CAPABILITY_DENIED, HOST_RC_OK,
    WasmSandboxEngine, WasmSandboxError,
};
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::{Duration, timeout};
use tokio_util::sync::CancellationToken;

/// 開発用のソフトウェア署名器（ADR-0041）。
fn dev_signer() -> Arc<dyn ApprovalSigner> {
    Arc::new(SoftwareSigner::generate().expect("software signer"))
}

/// 承認者 `approver` の開発用署名デバイスを登録した `StoreConfig` と、その署名器。
fn attested_config(approver: &str) -> (StoreConfig, Arc<dyn ApprovalSigner>) {
    let signer = dev_signer();
    let mut approval_devices = DeviceRegistry::new();
    approval_devices
        .register_signer(approver, signer.as_ref())
        .expect("register signer");
    (
        StoreConfig {
            approval_devices,
            ..StoreConfig::default()
        },
        signer,
    )
}

fn full_workspace_manifest(subject: &str) -> CapabilityManifest {
    CapabilityManifest {
        task_name: "Integration Test".to_string(),
        justification: "Test workspace operations".to_string(),
        requested_subject: subject.to_string(),
        requested_actions: [
            "workspace.inspect_summary",
            "workspace.add_task",
            "workspace.toggle_task",
            "workspace.set_release_note",
            "workspace.set_lock",
            "workspace.publish_release",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        resource_prefix: "/workspace".to_string(),
        max_side_effect: SideEffectLevel::Irreversible,
        ttl_ms: 60_000,
        max_effect_budget: 20,
    }
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires tokio multi-thread runtime unsupported under Miri"
)]
async fn shadow_branch_isolation_auto_rebase_and_conflict_detection() {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let (store, handle) = OsCoreStore::<WorkspaceDomain>::spawn(auth.clone(), 1, 128);
    let mut events = store.subscribe_events();
    let token = auth.approve_manifest(&full_workspace_manifest("ai-1"));

    // 1. AI が Reversible 操作を実行 -> ShadowBranch に隔離、Main は無傷
    let out = store
        .dispatch_agent(
            "ai-1",
            token.clone(),
            None,
            WorkspaceAction::SetReleaseNote {
                note: "Draft v1".to_string(),
            },
        )
        .await
        .expect("shadow action");
    let branch_id = match out {
        DispatchOutcome::IsolatedInShadow {
            branch_id, diff, ..
        } => {
            assert_eq!(diff.entries.len(), 1);
            branch_id
        }
        other => panic!("expected IsolatedInShadow, got {other:?}"),
    };
    assert_eq!(store.snapshot().main_state.release_note, "");

    // 2. AI が Irreversible 操作を要求 -> 承認待ちで凍結
    let out2 = store
        .dispatch_agent(
            "ai-1",
            token.clone(),
            Some(branch_id),
            WorkspaceAction::PublishRelease {
                version: "1.0.0".to_string(),
                target_endpoint: "https://prod.local".to_string(),
            },
        )
        .await
        .expect("irreversible should freeze");
    assert!(matches!(out2, DispatchOutcome::AwaitingApproval { .. }));

    // 凍結中のブランチへ追加アクションを送ると BranchFrozen で拒否される
    let frozen_err = store
        .dispatch_agent(
            "ai-1",
            token.clone(),
            Some(branch_id),
            WorkspaceAction::SetReleaseNote {
                note: "sneaky edit".to_string(),
            },
        )
        .await;
    assert!(matches!(frozen_err, Err(StoreError::BranchFrozen(_))));

    // 3. 人間が並行して無関係な低優先度タスクを Main に追加 -> 自動リベース成功！
    store
        .dispatch_human(
            "human-1",
            WorkspaceAction::AddTask {
                id: "T-low".to_string(),
                title: "Update README".to_string(),
                priority: 1,
            },
        )
        .await
        .expect("human update");

    let snap = store.snapshot();
    assert!(snap.shadow_branches.contains_key(&branch_id));
    let rebased = snap.shadow_branches.get(&branch_id).unwrap();
    assert_eq!(rebased.base_revision, snap.revision);
    assert!(rebased.draft_state.tasks.contains_key("T-low"));
    assert_eq!(rebased.draft_state.release_note, "Draft v1");

    // 4. 人間が高優先度未完了タスクを追加 -> publish の guard 前提が崩れ、自動リベースで Conflict 破棄！
    store
        .dispatch_human(
            "human-1",
            WorkspaceAction::AddTask {
                id: "T-blocker".to_string(),
                title: "Critical security bug".to_string(),
                priority: 5,
            },
        )
        .await
        .expect("human adds blocker");

    assert!(
        !store.snapshot().shadow_branches.contains_key(&branch_id),
        "conflicted shadow branch must be discarded"
    );

    // BranchConflicted イベントが通知されていることを確認
    let mut saw_conflict = false;
    while let Ok(ev) = events.try_recv() {
        if let StoreEvent::BranchConflicted { branch_id: bid, .. } = ev {
            if bid == branch_id {
                saw_conflict = true;
            }
        }
    }
    assert!(saw_conflict, "expected StoreEvent::BranchConflicted");

    store.shutdown().await;
    let _ = handle.await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio timer/runtime unsupported under Miri")]
async fn approve_commits_atomically_and_runs_async_effect_while_reject_rolls_back() {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let (config, signer) = attested_config("human-1");
    let (store, handle) =
        OsCoreStore::<WorkspaceDomain>::spawn_with_config(auth.clone(), 1, 128, config);
    let mut events = store.subscribe_events();
    let token = auth.approve_manifest(&full_workspace_manifest("ai-2"));

    // Branch A: 作成後に却下（ゼロコストロールバック）
    let DispatchOutcome::IsolatedInShadow {
        branch_id: b_reject,
        ..
    } = store
        .dispatch_agent(
            "ai-2",
            token.clone(),
            None,
            WorkspaceAction::SetReleaseNote {
                note: "Will be rejected".to_string(),
            },
        )
        .await
        .unwrap()
    else {
        unreachable!()
    };
    store.reject_branch("human-1", b_reject).await.unwrap();
    assert!(store.snapshot().shadow_branches.is_empty());
    assert_eq!(store.snapshot().main_state.release_note, "");

    // Branch B: 編集 + 不可逆リリース -> 承認 -> 非同期 Effect 完了
    let DispatchOutcome::IsolatedInShadow {
        branch_id: b_approve,
        ..
    } = store
        .dispatch_agent(
            "ai-2",
            token.clone(),
            None,
            WorkspaceAction::SetReleaseNote {
                note: "Approved release".to_string(),
            },
        )
        .await
        .unwrap()
    else {
        unreachable!()
    };
    store
        .dispatch_agent(
            "ai-2",
            token.clone(),
            Some(b_approve),
            WorkspaceAction::PublishRelease {
                version: "2.0.0".to_string(),
                target_endpoint: "https://cdn.local".to_string(),
            },
        )
        .await
        .unwrap();

    let approve_out = store
        .approve_branch_with_signer("human-1", b_approve, None, signer.as_ref())
        .await
        .unwrap();
    let dispatched_id = match approve_out {
        DispatchOutcome::Approved {
            dispatched_effect, ..
        } => dispatched_effect.expect("effect must be dispatched"),
        other => panic!("unexpected outcome: {other:?}"),
    };

    // 非同期 Effect 完了を待機
    timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(StoreEvent::EffectCompleted { effect_id, .. }) = events.recv().await {
                if effect_id == dispatched_id {
                    break;
                }
            }
        }
    })
    .await
    .expect("async effect should finish within timeout");

    let snap = store.snapshot();
    assert_eq!(snap.main_state.release_note, "Approved release");
    assert_eq!(snap.main_state.published_releases.len(), 1);
    assert_eq!(snap.main_state.published_releases[0].version, "2.0.0");

    store.shutdown().await;
    let _ = handle.await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime unsupported under Miri")]
async fn dual_projection_guarantees_ui_and_mcp_guard_equivalence() {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let (store, handle) = OsCoreStore::<WorkspaceDomain>::spawn(auth.clone(), 1, 128);
    let full_token = auth.approve_manifest(&full_workspace_manifest("ai-dual"));

    let assert_ui_mcp_match = |view_label: &str| {
        let view = store.read_view();
        let mcp_tools = view.active_mcp_tools(&full_token, None);
        let ui_root = view.project_view();
        let main_panel = &ui_root.children[0];

        let mcp_enabled: BTreeSet<String> = mcp_tools.into_iter().map(|t| t.name).collect();
        let ui_enabled: BTreeSet<String> = main_panel
            .children
            .iter()
            .filter(|n| n.enabled)
            .map(|n| n.id.trim_start_matches("btn:").to_string())
            .collect();

        assert_eq!(
            mcp_enabled, ui_enabled,
            "Dual Projection mismatch at stage: {view_label}"
        );
    };

    // 初期状態（release_note 空なので publish_release は両方無効）
    assert_ui_mcp_match("initial_empty_note");
    assert!(
        !store
            .read_view()
            .active_mcp_tools(&full_token, None)
            .iter()
            .any(|t| t.name == "workspace.publish_release")
    );

    // release_note を入力 -> publish_release が UI/MCP 両方で同時に有効化
    store
        .dispatch_human(
            "human",
            WorkspaceAction::SetReleaseNote {
                note: "Ready".to_string(),
            },
        )
        .await
        .unwrap();
    assert_ui_mcp_match("note_filled");
    assert!(
        store
            .read_view()
            .active_mcp_tools(&full_token, None)
            .iter()
            .any(|t| t.name == "workspace.publish_release")
    );

    // workspace をロック -> 編集系・publish 系すべてが UI/MCP 両方で同時に無効化
    store
        .dispatch_human("human", WorkspaceAction::SetWorkspaceLock { locked: true })
        .await
        .unwrap();
    assert_ui_mcp_match("workspace_locked");

    store.shutdown().await;
    let _ = handle.await;
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn wasm_sandbox_capability_confinement_aot_and_fuel_limit() {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let (store, handle) = OsCoreStore::<WorkspaceDomain>::spawn(auth.clone(), 1, 128);
    let sandbox = WasmSandboxEngine::new().unwrap();

    // 1. AOT 事前コンパイル + ゲストから Reversible & Irreversible 操作を連続実行
    let cmd1 = r#"{"tool":"workspace.set_release_note","args":{"note":"from-wasm"}}"#;
    let cmd2 = r#"{"tool":"workspace.publish_release","args":{"version":"3.0.0","target_endpoint":"https://edge"}}"#;
    let cmd1_esc = cmd1.replace('\\', "\\\\").replace('"', "\\\"");
    let cmd2_esc = cmd2.replace('\\', "\\\\").replace('"', "\\\"");
    let agent_wat = format!(
        r#"
        (module
            (import "os_mcp" "dispatch_action" (func $dispatch (param i32 i32) (result i32)))
            (import "os_mcp" "read_state" (func $read_state (param i32 i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "{cmd1_esc}")
            (data (i32.const 200) "{cmd2_esc}")
            (func (export "run") (result i32)
                (local $rc1 i32)
                (local $state_len i32)
                (local.set $rc1 (call $dispatch (i32.const 0) (i32.const {len1})))
                (if (i32.ne (local.get $rc1) (i32.const 0))
                    (then (return (local.get $rc1)))
                )
                (local.set $state_len (call $read_state (i32.const 512) (i32.const 4096)))
                (if (i32.le_s (local.get $state_len) (i32.const 0))
                    (then (return (i32.const -99)))
                )
                (call $dispatch (i32.const 200) (i32.const {len2}))
            )
        )
    "#,
        len1 = cmd1.len(),
        len2 = cmd2.len()
    );

    let aot_bytes = sandbox.precompile(agent_wat.as_bytes()).unwrap();
    assert_ne!(aot_bytes, [] as [u8; 0]);
    let module = sandbox.compile(agent_wat.as_bytes()).unwrap();

    // 1a. Reversible までに縮小されたトークンを渡すと、2番目の Irreversible 呼び出しがホスト境界で拒否される
    let root_token = auth.approve_manifest(&full_workspace_manifest("wasm-bot"));
    let restricted = root_token
        .attenuate(Caveat::MaxSideEffect(SideEffectLevel::Reversible))
        .unwrap();
    let rep_denied = sandbox
        .run_guest(
            module.clone(),
            GuestRunConfig {
                fuel_limit: 100_000,
                agent_id: "wasm-bot".to_string(),
                bound_token: restricted,
                initial_branch: None,
                entry_fn: "run".to_string(),
            },
            store.clone(),
        )
        .await
        .unwrap();
    assert_eq!(rep_denied.return_code, HOST_RC_CAPABILITY_DENIED);
    assert_eq!(rep_denied.dispatched_count, 2);

    // 1b. フル権限トークンなら 1番目=OK(0), 2番目=AwaitingApproval(1) で凍結
    let rep_ok = sandbox
        .run_guest(
            module,
            GuestRunConfig {
                fuel_limit: 100_000,
                agent_id: "wasm-bot".to_string(),
                bound_token: root_token.clone(),
                initial_branch: None,
                entry_fn: "run".to_string(),
            },
            store.clone(),
        )
        .await
        .unwrap();
    assert_eq!(rep_ok.return_code, HOST_RC_AWAITING_APPROVAL);
    assert!(rep_ok.fuel_consumed > 0);
    assert!(rep_ok.active_branch.is_some());

    // 2. 無限ループ Wasm ゲストは Fuel 上限で決定論的にトラップ
    let inf_wat = r#"
        (module
            (memory (export "memory") 1)
            (func (export "run") (result i32)
                (loop $l (br $l))
                (i32.const 0)
            )
        )
    "#;
    let inf_mod = sandbox.compile(inf_wat.as_bytes()).unwrap();
    let err = sandbox
        .run_guest(
            inf_mod,
            GuestRunConfig {
                fuel_limit: 5_000,
                agent_id: "wasm-bot".to_string(),
                bound_token: root_token,
                initial_branch: None,
                entry_fn: "run".to_string(),
            },
            store.clone(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        WasmSandboxError::OutOfFuel { fuel_limit: 5_000 }
    ));
    let _ = HOST_RC_OK;

    store.shutdown().await;
    let _ = handle.await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime unsupported under Miri")]
async fn mcp_router_jsonrpc_dynamic_filtering_and_tool_call() {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let (store, handle) = OsCoreStore::<WorkspaceDomain>::spawn(auth.clone(), 1, 128);
    let router = McpRouter::new(store.clone());

    let token = auth.approve_manifest(&full_workspace_manifest("mcp-client"));
    let mut branch = None;

    // 1. tools/list: 先頭2つは KVキャッシュ固定化用メタツール、publish_release は guard 未達で除外
    let list_resp = router
        .handle_request(
            "mcp-client",
            &token,
            &mut branch,
            JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: json!(1),
                method: "tools/list".to_string(),
                params: json!({}),
            },
        )
        .await;
    let tools = list_resp.result.unwrap()["tools"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(tools[0]["name"], "os.inspect_state");
    assert_eq!(tools[1]["name"], "os.get_branch_diff");
    assert!(
        !tools
            .iter()
            .any(|t| t["name"] == "workspace.publish_release")
    );

    // 2. tools/call: release_note を設定 -> ShadowBranch が作成される
    let call_resp = router
        .handle_request(
            "mcp-client",
            &token,
            &mut branch,
            JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: json!(2),
                method: "tools/call".to_string(),
                params: json!({
                    "name": "workspace.set_release_note",
                    "arguments": { "note": "MCP updated note" }
                }),
            },
        )
        .await;
    assert!(call_resp.error.is_none());
    assert!(branch.is_some());

    // 3. 再度 tools/list: ShadowBranch の状態に対して guard が通り、publish_release が動的に出現！
    let list_resp2 = router
        .handle_request(
            "mcp-client",
            &token,
            &mut branch,
            JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: json!(3),
                method: "tools/list".to_string(),
                params: json!({}),
            },
        )
        .await;
    let tools2 = list_resp2.result.unwrap()["tools"]
        .as_array()
        .unwrap()
        .clone();
    assert!(
        tools2
            .iter()
            .any(|t| t["name"] == "workspace.publish_release")
    );

    store.shutdown().await;
    let _ = handle.await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime unsupported under Miri")]
async fn dynamic_risk_escalation_freezes_reversible_and_denies_extreme_risk() {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let mut policy = RiskPolicy {
        sensitive_resource_prefixes: vec!["/workspace/lock".to_string()],
        escalate_threshold: 55,
        sensitive_resource_penalty: 30,
        hard_deny_threshold: Some(95),
        ..RiskPolicy::default()
    };
    policy
        .trusted_destinations
        .insert("https://trusted.local".to_string());

    let (store, handle) =
        OsCoreStore::<WorkspaceDomain>::spawn_with_policy(auth.clone(), 1, 128, policy);
    let mut events = store.subscribe_events();
    let token = auth.approve_manifest(&full_workspace_manifest("ai-risk"));

    // 1. 低リスクの Reversible 操作は承認疲れなく ShadowBranch へ隔離通過
    let low = store
        .dispatch_agent(
            "ai-risk",
            token.clone(),
            None,
            WorkspaceAction::AddTask {
                id: "T-10".to_string(),
                title: "Safe reversible task".to_string(),
                priority: 2,
            },
        )
        .await
        .expect("low risk reversible task should isolate in shadow");
    assert!(matches!(low, DispatchOutcome::IsolatedInShadow { .. }));

    // 2. 機密リソース (/workspace/lock) に対する Reversible 操作は動的スコア超過で承認待ちへエスカレーション
    let escalated = store
        .dispatch_agent(
            "ai-risk",
            token.clone(),
            None,
            WorkspaceAction::SetWorkspaceLock { locked: true },
        )
        .await
        .expect("sensitive reversible action should escalate");
    let lock_branch = match escalated {
        DispatchOutcome::AwaitingApproval {
            branch_id,
            effect_id,
            risk_score,
            risk_factors,
            side_effect,
            ..
        } => {
            assert_eq!(effect_id, None);
            assert_eq!(side_effect, SideEffectLevel::Reversible);
            assert_eq!(risk_score, 60); // base 30 + sensitive 30
            assert!(risk_factors.iter().any(|f| matches!(
                f,
                RiskFactor::SensitiveResourcePath { pattern, .. } if pattern == "/workspace/lock"
            )));
            branch_id
        }
        other => panic!("expected AwaitingApproval, got {other:?}"),
    };

    // StoreEvent::ApprovalRequired がブロードキャストされたことを確認
    let mut saw_approval_event = false;
    while let Ok(ev) = events.try_recv() {
        if let StoreEvent::ApprovalRequired {
            branch_id,
            effect_id,
            risk_score,
            ..
        } = ev
        {
            if branch_id == lock_branch {
                assert_eq!(effect_id, None);
                assert_eq!(risk_score, 60);
                saw_approval_event = true;
            }
        }
    }
    assert!(saw_approval_event);

    // 人間承認により Reversible 昇格ブランチを Main へコミット（Effect なし）
    let approved = store
        .approve_branch("human-1", lock_branch, None)
        .await
        .expect("approve escalated reversible branch");
    assert!(matches!(
        approved,
        DispatchOutcome::Approved {
            dispatched_effect: None,
            ..
        }
    ));
    assert!(store.snapshot().main_state.workspace_locked);

    // 3. ロック解除＆ノート記入後、未知の外部宛先への Irreversible 操作は score=100 >= 95 で即時拒否
    store
        .dispatch_human(
            "human-1",
            WorkspaceAction::SetWorkspaceLock { locked: false },
        )
        .await
        .unwrap();
    store
        .dispatch_human(
            "human-1",
            WorkspaceAction::SetReleaseNote {
                note: "Ready for check".to_string(),
            },
        )
        .await
        .unwrap();

    let denied_err = store
        .dispatch_agent(
            "ai-risk",
            token.clone(),
            None,
            WorkspaceAction::PublishRelease {
                version: "9.9.9".to_string(),
                target_endpoint: "https://evil.example/drop".to_string(),
            },
        )
        .await
        .expect_err("untrusted destination must be denied");
    assert!(matches!(
        denied_err,
        StoreError::RiskPolicyDenied { score: 100, .. }
    ));
    assert_eq!(store.snapshot().shadow_branches.len(), 0);
    assert_eq!(store.snapshot().main_state.published_releases.len(), 0);

    let mut saw_denied_event = false;
    while let Ok(ev) = events.try_recv() {
        if let StoreEvent::RiskDenied {
            risk_score: 100, ..
        } = ev
        {
            saw_denied_event = true;
        }
    }
    assert!(saw_denied_event);

    // 4. 信頼済み宛先なら hard_deny_threshold 未満（85 < 95）となり Secure Chrome 承認ゲートへ送られる
    let trusted_out = store
        .dispatch_agent(
            "ai-risk",
            token,
            None,
            WorkspaceAction::PublishRelease {
                version: "1.2.0".to_string(),
                target_endpoint: "https://trusted.local/api".to_string(),
            },
        )
        .await
        .expect("trusted destination should await approval");
    assert!(matches!(
        trusted_out,
        DispatchOutcome::AwaitingApproval {
            effect_id: Some(_),
            risk_score: 85,
            side_effect: SideEffectLevel::Irreversible,
            ..
        }
    ));

    store.shutdown().await;
    let _ = handle.await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio TCP/runtime unsupported under Miri")]
async fn cli_approval_console_end_to_end_mcp_to_tcp_approval_and_effect() {
    async fn read_until_contains(
        reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
        needle: &str,
    ) -> String {
        let mut buf = String::new();
        timeout(Duration::from_secs(3), async {
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).await.unwrap();
                assert!(
                    n > 0,
                    "unexpected EOF while waiting for '{needle}'; got:\n{buf}"
                );
                buf.push_str(&line);
                if buf.contains(needle) {
                    return buf.clone();
                }
            }
        })
        .await
        .expect("timed out waiting for console output")
    }

    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let (config, signer) = attested_config("takumi");
    let (store, store_handle) =
        OsCoreStore::<WorkspaceDomain>::spawn_with_config(auth.clone(), 1, 128, config);
    let router = McpRouter::new(store.clone());

    // 1. 非ループバックアドレスへのバインドはセキュリティ境界として必ず拒否される
    let console = ApprovalConsole::new(store.clone(), "takumi").with_signer(signer.clone());
    let non_loopback = ApprovalConsoleServer::bind(
        &penumbra_hal_net::HostNetwork,
        "0.0.0.0:0",
        console.clone(),
        Some("secret".to_string()),
    )
    .await;
    assert_eq!(
        non_loopback.unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );

    // 2. ループバック上で認証付き承認コンソールサーバーを起動
    let secret = "penumbra-secret-token";
    let server = ApprovalConsoleServer::bind(
        &penumbra_hal_net::HostNetwork,
        "127.0.0.1:0",
        console,
        Some(secret.to_string()),
    )
    .await
    .expect("loopback bind should succeed");
    let addr = server.local_addr();
    let shutdown = CancellationToken::new();
    let server_handle = server.spawn(shutdown.clone());

    // 3. 不正トークン接続は即座に拒否・切断される
    let bad_stream = TcpStream::connect(addr).await.unwrap();
    let (bad_r, mut bad_w) = bad_stream.into_split();
    bad_w.write_all(b"AUTH wrong-token\n").await.unwrap();
    bad_w.flush().await.unwrap();
    let mut bad_lines = BufReader::new(bad_r).lines();
    let first_line = bad_lines.next_line().await.unwrap().unwrap();
    assert!(first_line.starts_with("ERR authentication failed"));

    // 4. 外部 MCP クライアント操作をシミュレート（Reversible -> Irreversible で承認待ち凍結）
    let token = auth.approve_manifest(&full_workspace_manifest("mcp-client"));
    let mut mcp_branch = None;

    let r1 = router
        .handle_request(
            "mcp-client",
            &token,
            &mut mcp_branch,
            JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: json!(1),
                method: "tools/call".to_string(),
                params: json!({
                    "name": "workspace.set_release_note",
                    "arguments": { "note": "Live console approved release" }
                }),
            },
        )
        .await;
    assert!(r1.error.is_none());

    let r2 = router
        .handle_request(
            "mcp-client",
            &token,
            &mut mcp_branch,
            JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: json!(2),
                method: "tools/call".to_string(),
                params: json!({
                    "name": "workspace.publish_release",
                    "arguments": { "version": "1.5.0", "target_endpoint": "https://edge.local" }
                }),
            },
        )
        .await;
    assert!(r2.error.is_none());

    // 5. 正規トークンで人間が承認コンソールへ TCP 接続し、list -> inspect -> approve を実行
    let client = TcpStream::connect(addr).await.unwrap();
    let (client_r, mut client_w) = client.into_split();
    let mut reader = BufReader::new(client_r);

    client_w
        .write_all(format!("AUTH {secret}\n").as_bytes())
        .await
        .unwrap();
    client_w.flush().await.unwrap();

    let mut auth_ack = String::new();
    reader.read_line(&mut auth_ack).await.unwrap();
    assert!(auth_ack.starts_with("OK authenticated"));

    // list コマンド
    client_w.write_all(b"list\n").await.unwrap();
    client_w.flush().await.unwrap();
    let list_out = read_until_contains(&mut reader, "Publish release 1.5.0").await;
    assert!(list_out.contains("AwaitingApproval"));

    // inspect コマンド（単一承認待ちブランチを自動選択）
    client_w.write_all(b"inspect\n").await.unwrap();
    client_w.flush().await.unwrap();
    let inspect_out = read_until_contains(&mut reader, "Live console approved release").await;
    assert!(inspect_out.contains("SECURE CHROME"));

    // approve コマンド -> Main コミット & 非同期 Effect 完了イベント通知
    client_w.write_all(b"approve\n").await.unwrap();
    client_w.flush().await.unwrap();
    let approve_out = read_until_contains(&mut reader, "APPROVED branch=").await;
    assert!(approve_out.contains("committed Main Rev="));

    let event_out = read_until_contains(&mut reader, "EffectCompleted").await;
    assert!(event_out.contains("[EVENT] EffectCompleted"));

    let snap = store.snapshot();
    assert_eq!(snap.main_state.published_releases.len(), 1);
    assert_eq!(snap.main_state.published_releases[0].version, "1.5.0");

    // 6. 2本目の ShadowBranch を MCP 経由で作成し、コンソールから reject で破棄
    let mut mcp_branch_2 = None;
    let r3 = router
        .handle_request(
            "mcp-client",
            &token,
            &mut mcp_branch_2,
            JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: json!(3),
                method: "tools/call".to_string(),
                params: json!({
                    "name": "workspace.set_release_note",
                    "arguments": { "note": "Should be rejected" }
                }),
            },
        )
        .await;
    assert!(r3.error.is_none());

    client_w.write_all(b"reject\n").await.unwrap();
    client_w.flush().await.unwrap();
    let reject_out = read_until_contains(&mut reader, "REJECTED branch=").await;
    assert!(reject_out.contains("rolled back at zero cost"));
    assert_eq!(store.snapshot().shadow_branches.len(), 0);
    assert_eq!(
        store.snapshot().main_state.release_note,
        "Live console approved release"
    );

    client_w.write_all(b"quit\n").await.unwrap();
    client_w.flush().await.unwrap();
    let _ = read_until_contains(&mut reader, "Closing approval console.").await;

    shutdown.cancel();
    let _ = server_handle.await;
    store.shutdown().await;
    let _ = store_handle.await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime unsupported under Miri")]
async fn layout_engine_integrates_with_live_store_dual_projection_and_approval_click() {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let (config, signer) = attested_config("takumi");
    let (store, store_handle) =
        OsCoreStore::<WorkspaceDomain>::spawn_with_config(auth.clone(), 1, 128, config);
    let mut events = store.subscribe_events();
    let token = auth.approve_manifest(&full_workspace_manifest("ai-layout"));

    // 1. AI が Reversible + Irreversible を実行し、Secure Chrome 承認待ちにする
    let out1 = store
        .dispatch_agent(
            "ai-layout",
            token.clone(),
            None,
            WorkspaceAction::SetReleaseNote {
                note: "Taffy click-approved release".to_string(),
            },
        )
        .await
        .unwrap();
    let DispatchOutcome::IsolatedInShadow { branch_id, .. } = out1 else {
        panic!("expected IsolatedInShadow");
    };

    let out2 = store
        .dispatch_agent(
            "ai-layout",
            token,
            Some(branch_id),
            WorkspaceAction::PublishRelease {
                version: "2.1.0".to_string(),
                target_endpoint: "https://taffy.local".to_string(),
            },
        )
        .await
        .unwrap();
    assert!(matches!(out2, DispatchOutcome::AwaitingApproval { .. }));

    // 2. Dual Projection の ViewNodeIr を Taffy RetainedLayoutEngine へ同期
    let view = store.read_view().project_view();
    let mut engine = RetainedLayoutEngine::new();
    let stats = engine.sync_and_compute(&view, 1280.0, 720.0).unwrap();
    assert!(stats.layout_recomputed);
    assert!(engine.has_secure_chrome());

    // 3. Secure Chrome 上の Approve ボタン中心をクリックし、ヒットテストで検証してから承認
    let approve_rect = engine.node_rect("kernel:btn_approve").unwrap().rect;
    let hit = engine
        .hit_test_interactive(
            approve_rect.x + approve_rect.width * 0.5,
            approve_rect.y + approve_rect.height * 0.5,
        )
        .expect("clicking center of kernel:btn_approve must hit");
    assert_eq!(hit.node_id, "kernel:btn_approve");

    store
        .approve_branch_with_signer("takumi", branch_id, None, signer.as_ref())
        .await
        .unwrap();

    timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(StoreEvent::EffectCompleted { .. }) = events.recv().await {
                break;
            }
        }
    })
    .await
    .expect("effect should complete");

    // 4. 承認・完了後の再射影＆再レイアウトで Secure Chrome が消え、Main にリリースが反映されている
    let post_view = store.read_view().project_view();
    let post_stats = engine.sync_and_compute(&post_view, 1280.0, 720.0).unwrap();
    assert!(post_stats.removed_nodes > 0);
    assert!(!engine.has_secure_chrome());
    assert_eq!(store.snapshot().main_state.published_releases.len(), 1);
    assert_eq!(
        store.snapshot().main_state.published_releases[0].version,
        "2.1.0"
    );

    store.shutdown().await;
    let _ = store_handle.await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime unsupported under Miri")]
async fn scene_ir_pipeline_end_to_end_from_store_to_gpu_instance_bytes() {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let (config, signer) = attested_config("takumi");
    let (store, store_handle) =
        OsCoreStore::<WorkspaceDomain>::spawn_with_config(auth.clone(), 1, 128, config);
    let mut events = store.subscribe_events();
    let token = auth.approve_manifest(&full_workspace_manifest("ai-scene"));

    let out1 = store
        .dispatch_agent(
            "ai-scene",
            token.clone(),
            None,
            WorkspaceAction::SetReleaseNote {
                note: "Scene IR pipeline test".to_string(),
            },
        )
        .await
        .unwrap();
    let DispatchOutcome::IsolatedInShadow { branch_id, .. } = out1 else {
        panic!("expected IsolatedInShadow");
    };

    let out2 = store
        .dispatch_agent(
            "ai-scene",
            token,
            Some(branch_id),
            WorkspaceAction::PublishRelease {
                version: "2.2.0".to_string(),
                target_endpoint: "https://scene.local".to_string(),
            },
        )
        .await
        .unwrap();
    assert!(matches!(out2, DispatchOutcome::AwaitingApproval { .. }));

    let snap = store.snapshot();
    let diff_count = snap.primary_shadow().map_or(0, |b| b.diff.entries.len());
    let view = store.read_view().project_view();
    let mut engine = RetainedLayoutEngine::new();
    engine.sync_and_compute(&view, 1280.0, 720.0).unwrap();

    let builder = SceneIrBuilder::default();
    let frame = builder
        .build_frame(
            engine.computed_nodes(),
            1280.0,
            720.0,
            snap.has_pending_approval(),
            diff_count,
        )
        .unwrap();
    assert!(frame.diff_summary.secure_chrome_injected);
    assert_ne!(frame.buckets.shadow_diff_layer, []);
    assert_eq!(
        frame.to_gpu_bytes().len(),
        frame.instance_count() * QUAD_INSTANCE_BYTE_SIZE
    );

    store
        .approve_branch_with_signer("takumi", branch_id, None, signer.as_ref())
        .await
        .unwrap();

    timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(StoreEvent::EffectCompleted { .. }) = events.recv().await {
                break;
            }
        }
    })
    .await
    .expect("effect should complete");

    let post_snap = store.snapshot();
    let post_view = store.read_view().project_view();
    engine.sync_and_compute(&post_view, 1280.0, 720.0).unwrap();
    let post_frame = builder
        .build_frame(
            engine.computed_nodes(),
            1280.0,
            720.0,
            post_snap.has_pending_approval(),
            0,
        )
        .unwrap();
    assert!(!post_frame.diff_summary.secure_chrome_injected);
    assert_eq!(post_frame.buckets.secure_chrome_layer.len(), 0);

    store.shutdown().await;
    let _ = store_handle.await;
}

/// GPU を使うテストを直列化するロック。
///
/// CI のソフトウェア Vulkan（lavapipe）は、同一プロセス内で複数のデバイスを同時に作成・描画すると
/// SIGSEGV で落ちることがある。GPU テストは他のテストとは並列に走らせてよいが、GPU テスト同士は
/// 並列にしない。`tokio::sync::Mutex` はランタイムをまたいで使え、`.await` をまたいで保持できる。
static GPU_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
#[cfg_attr(miri, ignore = "requires wgpu GPU/driver unsupported under Miri")]
async fn wgpu_headless_compositor_renders_3_layers_and_secure_chrome_border() {
    let _gpu = GPU_TEST_LOCK.lock().await;
    let mut compositor = match GpuCompositor::new_headless().await {
        Ok(c) => c,
        Err(CompositorError::NoAdapterAvailable) => return,
        Err(err) => panic!("unexpected wgpu headless initialization error: {err}"),
    };

    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let (config, signer) = attested_config("takumi");
    let (store, store_handle) =
        OsCoreStore::<WorkspaceDomain>::spawn_with_config(auth.clone(), 1, 128, config);
    let mut events = store.subscribe_events();
    let read_view = store.read_view();

    // 1. Frame 1 (Main のみ, 640x360): 外周ピクセルは暗背景色
    let f1 = compositor
        .render_from_read_view(&read_view, 640, 360, false)
        .await
        .unwrap()
        .expect("initial frame must render");
    assert_eq!(f1.rgba_pixels.len(), 640 * 360 * 4);
    assert!(!f1.secure_chrome_active);
    let corner1 = f1.pixel_at(2, 2).unwrap();
    assert!(
        corner1[0] < 90,
        "expected dark perimeter before Secure Chrome, got {corner1:?}"
    );

    // 2. Frame 2 (状態変化なし): DirtyFrameTracker が描画をスキップする
    let f2 = compositor
        .render_from_read_view(&read_view, 640, 360, false)
        .await
        .unwrap();
    assert!(f2.is_none());
    assert_eq!(compositor.stats().frames_skipped_clean, 1);

    // 3. AI が Reversible + Irreversible を実行 -> Secure Chrome 凍結
    let token = auth.approve_manifest(&full_workspace_manifest("ai-gpu"));
    let out1 = store
        .dispatch_agent(
            "ai-gpu",
            token.clone(),
            None,
            WorkspaceAction::SetReleaseNote {
                note: "GPU rendered release".to_string(),
            },
        )
        .await
        .unwrap();
    let DispatchOutcome::IsolatedInShadow { branch_id, .. } = out1 else {
        panic!("expected IsolatedInShadow");
    };
    store
        .dispatch_agent(
            "ai-gpu",
            token,
            Some(branch_id),
            WorkspaceAction::PublishRelease {
                version: "2.3.0".to_string(),
                target_endpoint: "https://gpu.local".to_string(),
            },
        )
        .await
        .unwrap();

    // Frame 3 (Layer 0 + Layer 1 + Layer 2 Secure Chrome): 外周に赤色の警告枠が描画される
    let f3 = compositor
        .render_from_read_view(&read_view, 640, 360, false)
        .await
        .unwrap()
        .expect("Secure Chrome state change must trigger render");
    assert!(f3.secure_chrome_active);
    let corner3 = f3.pixel_at(2, 2).unwrap();
    assert!(
        corner3[0] > 180 && corner3[0] > corner3[1].saturating_add(80),
        "expected red Secure Chrome perimeter warning pixel at (2, 2), got {corner3:?}"
    );

    // 4. Secure Chrome の Approve ボタンをクリックし、承認完了後は警告枠が消える
    let approve_rect = compositor
        .layout_engine()
        .node_rect("kernel:btn_approve")
        .unwrap()
        .rect;
    let hit = compositor
        .hit_test_interactive(
            approve_rect.x + approve_rect.width * 0.5,
            approve_rect.y + approve_rect.height * 0.5,
        )
        .expect("kernel:btn_approve must be clickable");
    assert_eq!(hit.node_id, "kernel:btn_approve");

    store
        .approve_branch_with_signer("takumi", branch_id, None, signer.as_ref())
        .await
        .unwrap();

    timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(StoreEvent::EffectCompleted { .. }) = events.recv().await {
                break;
            }
        }
    })
    .await
    .expect("effect should complete");

    let f4 = compositor
        .render_from_read_view(&read_view, 640, 360, false)
        .await
        .unwrap()
        .expect("post-approval state change must trigger render");
    assert!(!f4.secure_chrome_active);
    let corner4 = f4.pixel_at(2, 2).unwrap();
    assert!(
        corner4[0] < 90,
        "expected dark perimeter after approval, got {corner4:?}"
    );

    store.shutdown().await;
    let _ = store_handle.await;
}

#[penumbra_ui_macros::ui_component(domain = "deploy_gate", runtime = penumbra_store)]
mod deploy_gate_ui {
    use penumbra_capability::SideEffectLevel;
    use serde::{Deserialize, Serialize};
    use serde_json::json;

    #[state]
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub(super) struct DeployState {
        pub(super) env_name: String,
        pub(super) tag: String,
        pub(super) checks_green: bool,
        pub(super) deployed_tag: Option<String>,
    }

    #[computed]
    fn has_tag(state: &DeployState) -> bool {
        !state.tag.trim().is_empty()
    }

    #[computed]
    fn env_valid(state: &DeployState) -> bool {
        !state.env_name.trim().is_empty()
    }

    #[computed(deps(has_tag, env_valid))]
    fn can_deploy(state: &DeployState, has_tag: &bool, env_valid: &bool) -> bool {
        *has_tag && *env_valid && state.checks_green
    }

    #[actions]
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub(super) enum DeployAction {
        #[action(
            tool = "deploy_gate.inspect",
            label = "Inspect Deploy",
            description = "Inspect deploy state",
            side_effect = SideEffectLevel::ReadOnly,
            guard = true,
            guard_reason = "always allowed",
            schema = json!({ "type": "object", "properties": {} }),
        )]
        Inspect,
        #[action(
            tool = "deploy_gate.set_tag",
            label = "Set Release Tag",
            description = "Set candidate tag (Reversible)",
            side_effect = SideEffectLevel::Reversible,
            guard = computed.env_valid,
            guard_reason = "environment name must not be empty",
            schema = json!({
                "type": "object",
                "required": ["tag"],
                "properties": { "tag": { "type": "string" } }
            }),
        )]
        SetTag { tag: String },
        #[action(
            tool = "deploy_gate.set_checks",
            label = "Set Checks",
            description = "Set CI check state",
            side_effect = SideEffectLevel::Reversible,
            guard = true,
            guard_reason = "always allowed",
            schema = json!({
                "type": "object",
                "required": ["green"],
                "properties": { "green": { "type": "boolean" } }
            }),
        )]
        SetChecks { green: bool },
        #[action(
            tool = "deploy_gate.deploy",
            label = "Deploy Now",
            description = "Deploy release tag (Irreversible)",
            side_effect = SideEffectLevel::Irreversible,
            guard = computed.can_deploy,
            guard_reason = "tag, environment, and green checks required",
            schema = json!({ "type": "object", "properties": {} }),
        )]
        Deploy,
    }
}

#[derive(Debug)]
struct DeployDomain;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum DeployEffect {
    PushTag { tag: String },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum DeployEffectResult {
    Pushed { tag: String },
}

impl StateDomain for DeployDomain {
    type State = deploy_gate_ui::DeployState;
    type Computed = deploy_gate_ui::Computed;
    type Action = deploy_gate_ui::DeployAction;
    type Effect = DeployEffect;
    type EffectResult = DeployEffectResult;

    fn domain_name() -> &'static str {
        deploy_gate_ui::DOMAIN_NAME
    }

    fn initial_state() -> Self::State {
        deploy_gate_ui::DeployState {
            env_name: "staging".to_string(),
            tag: String::new(),
            checks_green: false,
            deployed_tag: None,
        }
    }

    fn compute(state: &Self::State) -> Self::Computed {
        deploy_gate_ui::evaluate_computed(state)
    }

    fn action_meta(action: &Self::Action) -> ActionMeta {
        let name = deploy_gate_ui::action_tool_name(action).to_string();
        let side_effect = deploy_gate_ui::action_side_effect(action);
        ActionMeta {
            name,
            resource: "/deploy_gate".to_string(),
            side_effect,
            cost: u32::from(side_effect != SideEffectLevel::ReadOnly),
            risk_score: match side_effect {
                SideEffectLevel::ReadOnly => 0,
                SideEffectLevel::Reversible => 20,
                SideEffectLevel::Irreversible => 75,
            },
            summary: format!("deploy action {action:?}"),
            external_destination: None,
            monetary_amount: None,
        }
    }

    fn check_guard(
        state: &Self::State,
        computed: &Self::Computed,
        action: &Self::Action,
    ) -> Result<(), String> {
        deploy_gate_ui::check_guard(state, computed, action)
    }

    fn transition(state: &Self::State, action: &Self::Action) -> TransitionOutput<Self> {
        match action {
            deploy_gate_ui::DeployAction::Inspect => TransitionOutput {
                new_state: state.clone(),
                pending_effect: None,
                read_result: Some(json!({
                    "env": state.env_name,
                    "tag": state.tag,
                    "checks_green": state.checks_green,
                })),
            },
            deploy_gate_ui::DeployAction::SetTag { tag } => {
                let mut next = state.clone();
                next.tag.clone_from(tag);
                TransitionOutput {
                    new_state: next,
                    pending_effect: None,
                    read_result: None,
                }
            }
            deploy_gate_ui::DeployAction::SetChecks { green } => {
                let mut next = state.clone();
                next.checks_green = *green;
                TransitionOutput {
                    new_state: next,
                    pending_effect: None,
                    read_result: None,
                }
            }
            deploy_gate_ui::DeployAction::Deploy => TransitionOutput {
                new_state: state.clone(),
                pending_effect: Some(DeployEffect::PushTag {
                    tag: state.tag.clone(),
                }),
                read_result: None,
            },
        }
    }

    fn apply_effect_result(state: &Self::State, result: Self::EffectResult) -> Self::State {
        let mut next = state.clone();
        match result {
            DeployEffectResult::Pushed { tag } => next.deployed_tag = Some(tag),
        }
        next
    }

    fn diff_states(base: &Self::State, draft: &Self::State) -> StateDiff {
        let mut entries = Vec::new();
        if base.tag != draft.tag {
            entries.push(DiffEntry {
                path: "/deploy_gate/tag".to_string(),
                kind: DiffKind::Modified,
                before: Some(base.tag.clone()),
                after: Some(draft.tag.clone()),
            });
        }
        if base.checks_green != draft.checks_green {
            entries.push(DiffEntry {
                path: "/deploy_gate/checks_green".to_string(),
                kind: DiffKind::Modified,
                before: Some(base.checks_green.to_string()),
                after: Some(draft.checks_green.to_string()),
            });
        }
        StateDiff { entries }
    }

    fn project_mcp_tools(state: &Self::State, computed: &Self::Computed) -> Vec<McpToolSpec> {
        deploy_gate_ui::project_mcp_tools(state, computed)
    }

    fn project_view(
        main: &Self::State,
        main_computed: &Self::Computed,
        shadow: Option<(&Self::State, &Self::Computed)>,
        awaiting_approval: bool,
    ) -> ViewNodeIr {
        let mut children = vec![deploy_gate_ui::project_view_tree(
            main,
            main_computed,
            0,
            "Deploy Main",
            None,
        )];
        if let Some((draft, draft_computed)) = shadow {
            children.push(deploy_gate_ui::project_view_tree(
                draft,
                draft_computed,
                1,
                "Deploy Shadow",
                Some("AI Preview".to_string()),
            ));
        }
        ViewNodeIr {
            id: "root:deploy_screen".to_string(),
            kind: "Screen".to_string(),
            label: "Deploy Gate".to_string(),
            enabled: true,
            layer_tag: 0,
            diff_badge: awaiting_approval.then(|| "APPROVAL".to_string()),
            children,
        }
    }

    fn parse_mcp_call(tool_name: &str, args: serde_json::Value) -> Result<Self::Action, String> {
        match tool_name {
            "deploy_gate.inspect" => Ok(deploy_gate_ui::DeployAction::Inspect),
            "deploy_gate.set_tag" => Ok(deploy_gate_ui::DeployAction::SetTag {
                tag: args["tag"]
                    .as_str()
                    .ok_or_else(|| "missing tag".to_string())?
                    .to_string(),
            }),
            "deploy_gate.set_checks" => Ok(deploy_gate_ui::DeployAction::SetChecks {
                green: args["green"]
                    .as_bool()
                    .ok_or_else(|| "missing green".to_string())?,
            }),
            "deploy_gate.deploy" => Ok(deploy_gate_ui::DeployAction::Deploy),
            other => Err(format!("unknown deploy tool '{other}'")),
        }
    }
}

impl EffectExecutor for DeployDomain {
    type Context = ();

    fn execute_effect(
        _ctx: std::sync::Arc<()>,
        effect: Self::Effect,
        cancel: CancellationToken,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Self::EffectResult, String>> + Send>,
    > {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err("cancelled".to_string());
            }
            match effect {
                DeployEffect::PushTag { tag } => Ok(DeployEffectResult::Pushed { tag }),
            }
        })
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime unsupported under Miri")]
async fn ui_component_macro_end_to_end_with_store_mcp_rebase_and_scene_ir() {
    let authority = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let (config, signer) = attested_config("takumi");
    let (store, store_handle) =
        OsCoreStore::<DeployDomain>::spawn_with_config(authority.clone(), 1, 64, config);
    let mut events = store.subscribe_events();
    let router = McpRouter::new(store.clone());
    let mut active_branch = None;

    let manifest = CapabilityManifest {
        task_name: "Macro Domain Test".to_string(),
        justification: "Exercise #[ui_component] domain with Store, MCP, and SceneIR".to_string(),
        requested_subject: "macro-bot".to_string(),
        requested_actions: [
            "deploy_gate.inspect",
            "deploy_gate.set_tag",
            "deploy_gate.set_checks",
            "deploy_gate.deploy",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        resource_prefix: "/deploy_gate".to_string(),
        max_side_effect: SideEffectLevel::Irreversible,
        ttl_ms: 60_000,
        max_effect_budget: 20,
    };
    let token = authority.approve_manifest(&manifest);

    // 1. 初期状態では checks_green = false & tag empty -> deploy_gate.deploy は MCP から非表示
    let list_before = router
        .handle_request(
            "macro-bot",
            &token,
            &mut active_branch,
            JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: json!(1),
                method: "tools/list".to_string(),
                params: json!({}),
            },
        )
        .await;
    let tools_before = list_before.result.unwrap()["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert!(!tools_before.iter().any(|t| t == "deploy_gate.deploy"));

    // 2. AI が ShadowBranch で tag="v3.0.0" を設定し、並行して人間が checks_green=true を設定（自動リベース）
    let call_tag = router
        .handle_request(
            "macro-bot",
            &token,
            &mut active_branch,
            JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: json!(2),
                method: "tools/call".to_string(),
                params: json!({
                    "name": "deploy_gate.set_tag",
                    "arguments": { "tag": "v3.0.0" }
                }),
            },
        )
        .await;
    assert!(call_tag.error.is_none());

    store
        .dispatch_human(
            "takumi",
            deploy_gate_ui::DeployAction::SetChecks { green: true },
        )
        .await
        .unwrap();

    let snap_rebased = store.read_view().snapshot();
    let (&branch_id, branch) = snap_rebased.shadow_branches.iter().next().unwrap();
    assert_eq!(active_branch, Some(branch_id));
    assert!(branch.draft_computed.can_deploy);
    assert_eq!(branch.draft_state.tag, "v3.0.0");
    assert!(branch.draft_state.checks_green);

    // 3. Rebase 後は MCP 上でも deploy_gate.deploy が活性化し、UI SceneIr でも Layer 1 ハッチング差分が出現
    let list_rebased = router
        .handle_request(
            "macro-bot",
            &token,
            &mut active_branch,
            JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: json!(3),
                method: "tools/list".to_string(),
                params: json!({}),
            },
        )
        .await;
    let tools_rebased = list_rebased.result.unwrap()["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert!(tools_rebased.iter().any(|t| t == "deploy_gate.deploy"));

    let screen = DeployDomain::project_view(
        &snap_rebased.main_state,
        &snap_rebased.main_computed,
        Some((&branch.draft_state, &branch.draft_computed)),
        false,
    );
    let mut layout = RetainedLayoutEngine::new();
    layout.sync_and_compute(&screen, 1280.0, 720.0).unwrap();
    let scene = SceneIrBuilder::default()
        .build_frame(
            layout.computed_nodes(),
            1280.0,
            720.0,
            false,
            branch.diff.entries.len(),
        )
        .unwrap();
    assert_eq!(
        scene.diff_summary.changed_button_ids,
        vec!["btn:deploy_gate.deploy".to_string()]
    );
    assert!(
        scene
            .buckets
            .shadow_diff_layer
            .iter()
            .any(|q| (q.flags & QUAD_FLAG_HATCH_PATTERN) != 0)
    );

    // 4. AI が Irreversible な deploy を発行 -> ShadowBranch 凍結 -> 人間承認で Effect 完了
    let call_deploy = router
        .handle_request(
            "macro-bot",
            &token,
            &mut active_branch,
            JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: json!(4),
                method: "tools/call".to_string(),
                params: json!({
                    "name": "deploy_gate.deploy",
                    "arguments": {}
                }),
            },
        )
        .await;
    assert!(call_deploy.error.is_none());
    let deploy_structured = &call_deploy.result.unwrap()["structuredContent"];
    assert!(deploy_structured.get("AwaitingApproval").is_some());
    assert!(store.read_view().snapshot().has_pending_approval());

    store
        .approve_branch_with_signer("takumi", branch_id, None, signer.as_ref())
        .await
        .unwrap();

    timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(StoreEvent::EffectCompleted { .. }) = events.recv().await {
                break;
            }
        }
    })
    .await
    .expect("deploy effect should complete");

    let final_snap = store.read_view().snapshot();
    assert_eq!(
        final_snap.main_state.deployed_tag.as_deref(),
        Some("v3.0.0")
    );

    store.shutdown().await;
    let _ = store_handle.await;
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires wgpu GPU/software adapter and tokio runtime unsupported under Miri"
)]
async fn compositor_mini_app_full_lifecycle_click_hatching_and_secure_chrome_approval() {
    let _gpu = GPU_TEST_LOCK.lock().await;
    let mut compositor = match GpuCompositor::new_headless().await {
        Ok(c) => c,
        Err(CompositorError::NoAdapterAvailable) => {
            eprintln!("skipping mini-app headless GPU test: no wgpu adapter available");
            return;
        }
        Err(err) => panic!("unexpected compositor init failure: {err}"),
    };

    let (mut runtime, store_handle) = MiniAppRuntime::spawn_demo(Some(dev_signer()));
    let read_view = runtime.read_view();
    let mut events = runtime.store().subscribe_events();

    // 1. Frame 0 (Main UI) と Clean Frame スキップ
    let f0 = compositor
        .render_from_read_view(&read_view, 800, 600, false)
        .await
        .unwrap()
        .expect("initial mini-app frame must render");
    assert!(!f0.secure_chrome_active);
    assert!(
        compositor
            .render_from_read_view(&read_view, 800, 600, false)
            .await
            .unwrap()
            .is_none()
    );

    // 2. Main UI ボタンをクリック (btn:workspace.add_task) -> Main タスク追加 & Frame 1 描画
    let add_rect = compositor
        .layout_engine()
        .node_rect("btn:workspace.add_task")
        .unwrap()
        .rect;
    let (cmd_add, _) = runtime
        .handle_pointer_click(
            compositor.layout_engine(),
            add_rect.x + add_rect.width * 0.5,
            add_rect.y + add_rect.height * 0.5,
        )
        .await
        .unwrap();
    assert!(matches!(
        cmd_add,
        MiniAppCommand::HumanAction(WorkspaceAction::AddTask { .. })
    ));
    assert_eq!(read_view.snapshot().main_state.tasks.len(), 2);

    let f1 = compositor
        .render_from_read_view(&read_view, 800, 600, false)
        .await
        .unwrap()
        .expect("human click must dirty frame");
    assert!(!f1.secure_chrome_active);

    // 3. AI ドラフト発火 -> Layer 1 Shadow Diff 描画 & Shadow プレビューボタンクリックは無視
    runtime
        .execute_command(MiniAppCommand::TriggerAiDraft)
        .await
        .unwrap();
    let f2 = compositor
        .render_from_read_view(&read_view, 800, 600, false)
        .await
        .unwrap()
        .expect("AI shadow draft must dirty frame");
    assert!(!f2.secure_chrome_active);
    assert!(f2.instance_count > f1.instance_count);

    let shadow_btn_rect = compositor
        .layout_engine()
        .node_rect("shadow:btn:workspace.publish_release")
        .unwrap()
        .rect;
    let (cmd_shadow, _) = runtime
        .handle_pointer_click(
            compositor.layout_engine(),
            shadow_btn_rect.x + shadow_btn_rect.width * 0.5,
            shadow_btn_rect.y + shadow_btn_rect.height * 0.5,
        )
        .await
        .unwrap();
    assert!(matches!(
        cmd_shadow,
        MiniAppCommand::IgnoredShadowPreview { .. }
    ));

    // 4. AI プレビュー中に人間が Main 側 AddTask をクリック -> 自動リベース
    let add_rect2 = compositor
        .layout_engine()
        .node_rect("btn:workspace.add_task")
        .unwrap()
        .rect;
    let (cmd_concurrent, _) = runtime
        .handle_pointer_click(
            compositor.layout_engine(),
            add_rect2.x + add_rect2.width * 0.5,
            add_rect2.y + add_rect2.height * 0.5,
        )
        .await
        .unwrap();
    assert!(matches!(
        cmd_concurrent,
        MiniAppCommand::HumanAction(WorkspaceAction::AddTask { .. })
    ));
    let snap_rebased = read_view.snapshot();
    assert_eq!(snap_rebased.main_state.tasks.len(), 3);
    assert_eq!(snap_rebased.shadow_branches.len(), 1);
    assert_eq!(
        snap_rebased.primary_shadow().unwrap().base_revision,
        snap_rebased.revision
    );

    // 5. AI Publish 発火 -> Secure Chrome 武装 (Frame 3 赤枠) & Layer 0 クリック遮断
    runtime
        .execute_command(MiniAppCommand::TriggerAiPublish)
        .await
        .unwrap();
    let f3 = compositor
        .render_from_read_view(&read_view, 800, 600, false)
        .await
        .unwrap()
        .expect("Secure Chrome activation must dirty frame");
    assert!(f3.secure_chrome_active);
    let corner3 = f3.pixel_at(2, 2).unwrap();
    assert!(
        corner3[0] > 180 && corner3[0] > corner3[1].saturating_add(80),
        "expected red Secure Chrome perimeter at (2, 2), got {corner3:?}"
    );

    let (cmd_blocked, _) = runtime
        .handle_pointer_click(
            compositor.layout_engine(),
            add_rect2.x + add_rect2.width * 0.5,
            add_rect2.y + add_rect2.height * 0.5,
        )
        .await
        .unwrap();
    assert!(matches!(
        cmd_blocked,
        MiniAppCommand::BlockedBySecureChrome { .. }
    ));
    assert_eq!(read_view.snapshot().main_state.tasks.len(), 3);

    // 6. Secure Chrome Approve ボタンをクリック -> Effect 完了 & 枠解除 (Frame 4)
    let approve_rect = compositor
        .layout_engine()
        .node_rect("kernel:btn_approve")
        .unwrap()
        .rect;
    let (cmd_approve, _) = runtime
        .handle_pointer_click(
            compositor.layout_engine(),
            approve_rect.x + approve_rect.width * 0.5,
            approve_rect.y + approve_rect.height * 0.5,
        )
        .await
        .unwrap();
    assert!(matches!(cmd_approve, MiniAppCommand::ApproveBranch(_)));

    timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(StoreEvent::EffectCompleted { .. }) = events.recv().await {
                break;
            }
        }
    })
    .await
    .expect("approved release effect must complete");

    assert_eq!(read_view.snapshot().main_state.published_releases.len(), 1);
    let f4 = compositor
        .render_from_read_view(&read_view, 800, 600, false)
        .await
        .unwrap()
        .expect("post-approval state change must trigger render");
    assert!(!f4.secure_chrome_active);
    let corner4 = f4.pixel_at(2, 2).unwrap();
    assert!(
        corner4[0] < 90,
        "expected dark perimeter after approval, got {corner4:?}"
    );

    // 7. 2巡目 AI Draft + Publish -> Secure Chrome Reject クリックでゼロコストロールバック
    runtime
        .execute_command(MiniAppCommand::TriggerAiDraft)
        .await
        .unwrap();
    runtime
        .execute_command(MiniAppCommand::TriggerAiPublish)
        .await
        .unwrap();
    let f5 = compositor
        .render_from_read_view(&read_view, 800, 600, false)
        .await
        .unwrap()
        .expect("second Secure Chrome frame must render");
    assert!(f5.secure_chrome_active);

    let reject_rect = compositor
        .layout_engine()
        .node_rect("kernel:btn_reject")
        .unwrap()
        .rect;
    let (cmd_reject, _) = runtime
        .handle_pointer_click(
            compositor.layout_engine(),
            reject_rect.x + reject_rect.width * 0.5,
            reject_rect.y + reject_rect.height * 0.5,
        )
        .await
        .unwrap();
    assert!(matches!(cmd_reject, MiniAppCommand::RejectBranch(_)));

    let post_reject = read_view.snapshot();
    assert_eq!(post_reject.shadow_branches.len(), 0);
    assert_eq!(post_reject.main_state.published_releases.len(), 1);

    runtime.shutdown().await;
    let _ = store_handle.await;
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires wgpu GPU/software adapter and tokio runtime unsupported under Miri"
)]
async fn wgpu_headless_compositor_frame_snapshot_regression_test() {
    let _gpu = GPU_TEST_LOCK.lock().await;
    let mut compositor = match GpuCompositor::new_headless().await {
        Ok(c) => c,
        Err(CompositorError::NoAdapterAvailable) => {
            eprintln!("skipping snapshot regression test: no wgpu adapter available");
            return;
        }
        Err(err) => panic!("unexpected compositor init failure: {err}"),
    };

    let (mut runtime, store_handle) = MiniAppRuntime::spawn_demo(Some(dev_signer()));
    let read_view = runtime.read_view();

    // 1. Frame 0: 初期 Main UI 描画とスナップショット検証
    let f0 = compositor
        .render_from_read_view(&read_view, 800, 600, false)
        .await
        .unwrap()
        .expect("initial mini-app frame must render");

    let sig0 = FrameSignature::from_frame(&f0, 8, 6).expect("signature from frame");
    assert_eq!(sig0.source_width, 800);
    assert_eq!(sig0.source_height, 600);
    assert_eq!(sig0.grid_cols, 8);
    assert_eq!(sig0.grid_rows, 6);
    assert_eq!(sig0.cells.len(), 48);

    let text0 = sig0.to_text();
    let parsed0 = FrameSignature::parse(&text0).expect("parse serialized snapshot");
    assert_eq!(parsed0, sig0);

    let tol = SnapshotTolerance::default();
    let diff0 = sig0.compare(&parsed0, &tol);
    assert!(diff0.passed(&tol));
    assert_eq!(diff0.mismatched_cells.len(), 0);

    // 2. Frame 1: AI ドラフト発火（Shadow Diff レイヤー）
    runtime
        .execute_command(MiniAppCommand::TriggerAiDraft)
        .await
        .unwrap();
    let f1 = compositor
        .render_from_read_view(&read_view, 800, 600, false)
        .await
        .unwrap()
        .expect("shadow draft frame must render");
    let sig1 = FrameSignature::from_frame(&f1, 8, 6).expect("signature f1");

    let diff_draft = sig0.compare(&sig1, &tol);
    assert!(
        diff_draft.max_channel_delta > 0,
        "AI draft must introduce visual changes"
    );

    // 3. Frame 2: AI Publish 発火（Secure Chrome モーダル赤枠）
    runtime
        .execute_command(MiniAppCommand::TriggerAiPublish)
        .await
        .unwrap();
    let f2 = compositor
        .render_from_read_view(&read_view, 800, 600, false)
        .await
        .unwrap()
        .expect("secure chrome frame must render");
    assert!(f2.secure_chrome_active);
    let sig2 = FrameSignature::from_frame(&f2, 8, 6).expect("signature f2");

    let diff_secure = sig0.compare(&sig2, &tol);
    assert!(
        !diff_secure.passed(&tol),
        "secure chrome frame must fail comparison against baseline main UI"
    );
    assert!(
        diff_secure.max_channel_delta >= tol.hard_limit,
        "delta should exceed hard limit"
    );

    // 4. 不合格判定とサマリーの動作確認
    let summary = diff_secure.summary(3);
    assert!(summary.contains("cell(s) over tolerance"));

    // 人為的退行テスト: sig0 を 1 セルだけ大幅に改変 (hard_limit 超え)
    let mut corrupted = sig0.clone();
    corrupted.cells[0] = [
        corrupted.cells[0][0].wrapping_add(100),
        corrupted.cells[0][1],
        corrupted.cells[0][2],
        corrupted.cells[0][3],
    ];
    let diff_corrupt = sig0.compare(&corrupted, &tol);
    assert!(
        !diff_corrupt.passed(&tol),
        "hard_limit violation must fail diff"
    );

    runtime.shutdown().await;
    let _ = store_handle.await;
}
