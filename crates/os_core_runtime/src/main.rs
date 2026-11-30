use os_core_runtime::demo_domain::{WorkspaceAction, WorkspaceDomain};
use os_core_runtime::{
    CapabilityAuthority, CapabilityManifest, Caveat, DispatchOutcome, GuestRunConfig, McpRouter,
    OsCoreStore, SideEffectLevel, StoreEvent, WasmSandboxEngine, WasmSandboxError,
};
use std::collections::BTreeSet;
use std::sync::Arc;
use tracing::info;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "os_core_runtime=info".into()),
        )
        .init();

    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--mcp-stdio") {
        run_mcp_stdio().await?;
    } else {
        run_core_boot_demo().await?;
    }

    Ok(())
}

/// 外部 LLM クライアントから stdio JSON-RPC 2.0 で接続できる MCP サーバーモード。
async fn run_mcp_stdio() -> Result<(), Box<dyn std::error::Error>> {
    let authority = Arc::new(CapabilityAuthority::new_ephemeral("penumbra-kernel"));
    let (store, _loop_handle) = OsCoreStore::<WorkspaceDomain>::spawn(authority.clone(), 1, 256);

    let manifest = CapabilityManifest {
        task_name: "External MCP Client Session".to_string(),
        justification: "Interactive AI session via stdio MCP".to_string(),
        requested_subject: "mcp-agent".to_string(),
        requested_actions: [
            "workspace.inspect_summary",
            "workspace.add_task",
            "workspace.toggle_task",
            "workspace.set_release_note",
            "workspace.publish_release",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        resource_prefix: "/workspace".to_string(),
        max_side_effect: SideEffectLevel::Irreversible,
        ttl_ms: 3_600_000,
        max_effect_budget: 50,
    };
    let token = authority.approve_manifest(&manifest);
    let router = McpRouter::new(store.clone());

    info!("Penumbra MCP stdio server ready (domain=workspace)");
    router.serve_stdio("mcp-agent".to_string(), token).await?;
    store.shutdown().await;
    Ok(())
}

/// Penumbra OS コアの4大原則を一気通貫で実証するブートデモ。
async fn run_core_boot_demo() -> Result<(), Box<dyn std::error::Error>> {
    println!("=== Penumbra AI-Native OS Core Runtime Boot Sequence ===");

    // 1. Root of Trust & OsCoreStore 起動
    let authority = Arc::new(CapabilityAuthority::new_ephemeral("penumbra-kernel"));
    let (store, loop_handle) = OsCoreStore::<WorkspaceDomain>::spawn(authority.clone(), 1, 256);
    let mut events = store.subscribe_events();
    let sandbox = WasmSandboxEngine::new()?;

    // 2. 事前宣言型 Capability マニフェストの承認
    let manifest = CapabilityManifest {
        task_name: "Prepare v1.0 Release".to_string(),
        justification: "Draft release notes and prepare deployment inside ShadowBranch".to_string(),
        requested_subject: "agent-release-bot".to_string(),
        requested_actions: [
            "workspace.inspect_summary",
            "workspace.add_task",
            "workspace.set_release_note",
            "workspace.publish_release",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        resource_prefix: "/workspace".to_string(),
        max_side_effect: SideEffectLevel::Irreversible,
        ttl_ms: 60_000,
        max_effect_budget: 20,
    };
    println!(
        "[1] Capability Manifest approved (risk_score={}/100)",
        manifest.risk_score()
    );
    let root_token = authority.approve_manifest(&manifest);

    // 3. サブエージェント向け縮小委譲（Attenuation）：Reversible 以下のみ許可
    let sub_token = root_token
        .attenuate(Caveat::MaxSideEffect(SideEffectLevel::Reversible))?
        .attenuate(Caveat::BoundSubject("wasm-draft-helper".to_string()))?;
    println!("[2] Attenuated sub-agent token minted (max_side_effect=Reversible)");

    // 4. Wasmtime サンドボックス内で AI ツールを実行（Capability はホスト側へ封じ込め）
    let cmd_json = r#"{"tool":"workspace.set_release_note","args":{"note":"v1.0: Capability + ShadowBranch core ready"}}"#;
    let cmd_escaped = cmd_json.replace('\\', "\\\\").replace('"', "\\\"");
    let guest_wat = format!(
        r#"
        (module
            (import "os_mcp" "dispatch_action" (func $dispatch (param i32 i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "{cmd_escaped}")
            (func (export "run") (result i32)
                (call $dispatch (i32.const 0) (i32.const {len}))
            )
        )
    "#,
        len = cmd_json.len()
    );
    let module = sandbox.compile(guest_wat.as_bytes())?;
    let report = sandbox
        .run_guest(
            module,
            GuestRunConfig {
                fuel_limit: 50_000,
                agent_id: "wasm-draft-helper".to_string(),
                bound_token: sub_token,
                initial_branch: None,
                entry_fn: "run".to_string(),
            },
            store.clone(),
        )
        .await?;
    let branch_id = report
        .active_branch
        .expect("Wasm guest created ShadowBranch");
    println!(
        "[3] Wasm guest isolated action in ShadowBranch {:?} (fuel_consumed={}/{})",
        branch_id.0, report.fuel_consumed, report.fuel_limit
    );
    println!(
        "    Main release_note is still untouched: {:?}",
        store.snapshot().main_state.release_note
    );

    // 5. 人間が並行して Main に別タスクを追加 -> 自動リベース（Auto-Rebase）が発動
    store
        .dispatch_human(
            "takumi",
            WorkspaceAction::AddTask {
                id: "T-2".to_string(),
                title: "Audit Wasm fuel limit".to_string(),
                priority: 2,
            },
        )
        .await?;
    println!(
        "[4] Human updated Main concurrently -> ShadowBranch auto-rebased to Rev {:?}",
        store.snapshot().revision
    );

    // 6. 親エージェントが同一ブランチ上で Irreversible 操作を実行 -> 承認ゲート起動
    let outcome = store
        .dispatch_agent(
            "agent-release-bot",
            root_token.clone(),
            Some(branch_id),
            WorkspaceAction::PublishRelease {
                version: "v1.0.0".to_string(),
                target_endpoint: "https://release.penumbra.local".to_string(),
            },
        )
        .await?;
    if let DispatchOutcome::AwaitingApproval {
        effect_id,
        risk_score,
        risk_factors,
        summary,
        ..
    } = outcome
    {
        println!(
            "[5] Irreversible action frozen at Secure Chrome Gate: effect={:?}, risk={risk_score} ({} factors), summary={summary}",
            effect_id.map(|id| id.0),
            risk_factors.len()
        );
    }

    // Dual Projection の確認：Layer 2 (Secure Chrome) が ViewNodeIR の最後尾へ強制挿入される
    let view = store.read_view().project_view();
    let top_layer = view.children.last().map(|n| (n.layer_tag, n.id.as_str()));
    println!("[6] Dual Projection ViewNodeIR top layer = {top_layer:?}");

    // 7. 人間が Secure Chrome で承認 -> O(1) 原子的コミット & 非同期 Effect 実行
    store.approve_branch("takumi", branch_id, None).await?;
    println!(
        "[7] Human approved ShadowBranch -> committed atomically, waiting for async Effect..."
    );

    // 非同期 Effect 完了イベントを待機
    loop {
        if let Ok(StoreEvent::EffectCompleted {
            effect_id,
            new_revision,
        }) = events.recv().await
        {
            println!(
                "[8] Async Effect {:?} completed -> Main updated to Rev {}",
                effect_id.0, new_revision.0
            );
            break;
        }
    }

    let final_snap = store.snapshot();
    println!(
        "    Published releases in Main: {:?}",
        final_snap.main_state.published_releases
    );

    // 8. 無限ループ Wasm 攻撃の Fuel 遮断実証
    let dos_wat = r#"
        (module
            (memory (export "memory") 1)
            (func (export "run") (result i32)
                (loop $inf (br $inf))
                (i32.const 0)
            )
        )
    "#;
    let dos_mod = sandbox.compile(dos_wat.as_bytes())?;
    let dos_res = sandbox
        .run_guest(
            dos_mod,
            GuestRunConfig {
                fuel_limit: 10_000,
                agent_id: "agent-release-bot".to_string(),
                bound_token: root_token,
                initial_branch: None,
                entry_fn: "run".to_string(),
            },
            store.clone(),
        )
        .await;
    match dos_res {
        Err(WasmSandboxError::OutOfFuel { fuel_limit }) => {
            println!(
                "[9] Infinite-loop Wasm DoS blocked deterministically (OutOfFuel at limit={fuel_limit})"
            );
        }
        other => println!("[9] Unexpected result: {other:?}"),
    }

    // アクティブツール一覧の確認
    let readonly_token = authority.mint(
        "observer",
        BTreeSet::from(["*".to_string()]),
        "/workspace",
        SideEffectLevel::ReadOnly,
        u64::MAX,
        0,
    );
    let visible_tools: Vec<String> = store
        .read_view()
        .active_mcp_tools(&readonly_token, None)
        .into_iter()
        .map(|t| t.name)
        .collect();
    println!("[10] Dynamic MCP tool filtering for ReadOnly capability: {visible_tools:?}");

    store.shutdown().await;
    let _ = loop_handle.await;
    println!("=== Penumbra Core Demo Finished Cleanly ===");
    Ok(())
}
