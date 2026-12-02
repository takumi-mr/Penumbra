//! `McpRouter` + `SlmOffloadRouter` + `OsCoreStore` の非同期結合テスト（ADR-0075）。

use penumbra_capability::env::Environment;
use penumbra_capability::{CapabilityAuthority, CapabilityManifest, SideEffectLevel};
use penumbra_core::core_types::{
    ActionMeta, DiffEntry, DiffKind, McpToolSpec, StateDiff, StateDomain, TransitionOutput,
    ViewNodeIr,
};
use penumbra_mcp::{
    JsonRpcRequest, McpRouter, ScriptedSlmBackend, SlmDirective, SlmOffloadPolicy,
    SlmOffloadRouter, SlmRunReport, SlmStopReason,
};
use penumbra_store::{EffectExecutor, OsCoreStore, StoreHandle};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct RepoState {
    files: BTreeMap<String, String>,
    locked: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct RepoComputed {
    file_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum RepoAction {
    ListFiles { prefix: String },
    ReadFile { path: String },
    WriteDraft { path: String, content: String },
    Publish {},
}

#[derive(Debug)]
struct RepoDomain;

impl StateDomain for RepoDomain {
    type State = RepoState;
    type Computed = RepoComputed;
    type Action = RepoAction;
    type Effect = String;
    type EffectResult = ();

    fn domain_name() -> &'static str {
        "repo"
    }

    fn initial_state() -> Self::State {
        let mut files = BTreeMap::new();
        files.insert(
            "src/main.rs".to_string(),
            "fn main() {\n    let x = 42;\n}\n".to_string(),
        );
        files.insert(
            "src/broken.json".to_string(),
            "{\"key\": [1, 2, }".to_string(),
        );
        RepoState {
            files,
            locked: false,
        }
    }

    fn compute(state: &Self::State) -> Self::Computed {
        RepoComputed {
            file_count: state.files.len(),
        }
    }

    fn action_meta(action: &Self::Action) -> ActionMeta {
        match action {
            RepoAction::ListFiles { prefix } => ActionMeta {
                name: "repo.list_files".to_string(),
                resource: format!("/repo/files/{prefix}"),
                side_effect: SideEffectLevel::ReadOnly,
                cost: 0,
                risk_score: 0,
                summary: "list files".to_string(),
                external_destination: None,
                monetary_amount: None,
            },
            RepoAction::ReadFile { path } => ActionMeta {
                name: "repo.read_file".to_string(),
                resource: format!("/repo/files/{path}"),
                side_effect: SideEffectLevel::ReadOnly,
                cost: 0,
                risk_score: 0,
                summary: format!("read {path}"),
                external_destination: None,
                monetary_amount: None,
            },
            RepoAction::WriteDraft { path, .. } => ActionMeta {
                name: "repo.write_draft".to_string(),
                resource: format!("/repo/files/{path}"),
                side_effect: SideEffectLevel::Reversible,
                cost: 1,
                risk_score: 20,
                summary: format!("write {path}"),
                external_destination: None,
                monetary_amount: None,
            },
            RepoAction::Publish {} => ActionMeta {
                name: "repo.publish".to_string(),
                resource: "/repo/publish".to_string(),
                side_effect: SideEffectLevel::Irreversible,
                cost: 5,
                risk_score: 85,
                summary: "publish repo".to_string(),
                external_destination: None,
                monetary_amount: None,
            },
        }
    }

    fn check_guard(
        state: &Self::State,
        _computed: &Self::Computed,
        action: &Self::Action,
    ) -> Result<(), String> {
        match action {
            RepoAction::ReadFile { path } if !state.files.contains_key(path) => {
                Err(format!("missing file '{path}'"))
            }
            RepoAction::WriteDraft { .. } | RepoAction::Publish {} if state.locked => {
                Err("repo is locked".to_string())
            }
            _ => Ok(()),
        }
    }

    fn transition(state: &Self::State, action: &Self::Action) -> TransitionOutput<Self> {
        match action {
            RepoAction::ListFiles { prefix } => {
                let matches: Vec<&String> = state
                    .files
                    .keys()
                    .filter(|p| p.starts_with(prefix.as_str()))
                    .collect();
                TransitionOutput {
                    new_state: state.clone(),
                    pending_effect: None,
                    read_result: Some(json!({ "paths": matches })),
                }
            }
            RepoAction::ReadFile { path } => TransitionOutput {
                new_state: state.clone(),
                pending_effect: None,
                read_result: state
                    .files
                    .get(path)
                    .map(|c| json!({ "path": path, "content": c })),
            },
            RepoAction::WriteDraft { path, content } => {
                let mut next = state.clone();
                next.files.insert(path.clone(), content.clone());
                TransitionOutput {
                    new_state: next,
                    pending_effect: None,
                    read_result: None,
                }
            }
            RepoAction::Publish {} => TransitionOutput {
                new_state: state.clone(),
                pending_effect: Some("publish".to_string()),
                read_result: None,
            },
        }
    }

    fn apply_effect_result(state: &Self::State, (): Self::EffectResult) -> Self::State {
        state.clone()
    }

    fn diff_states(base: &Self::State, draft: &Self::State) -> StateDiff {
        let mut entries = Vec::new();
        for (k, v) in &draft.files {
            if base.files.get(k) != Some(v) {
                entries.push(DiffEntry {
                    path: k.clone(),
                    kind: DiffKind::Modified,
                    before: base.files.get(k).cloned(),
                    after: Some(v.clone()),
                });
            }
        }
        StateDiff { entries }
    }

    fn project_mcp_tools(state: &Self::State, _computed: &Self::Computed) -> Vec<McpToolSpec> {
        vec![
            McpToolSpec {
                name: "repo.list_files".to_string(),
                description: "List repository files by prefix".to_string(),
                side_effect: SideEffectLevel::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["prefix"],
                    "additionalProperties": false,
                    "properties": { "prefix": { "type": "string" } }
                }),
                guard_passed: true,
                guard_reason: None,
            },
            McpToolSpec {
                name: "repo.read_file".to_string(),
                description: "Read repository file contents".to_string(),
                side_effect: SideEffectLevel::ReadOnly,
                input_schema: json!({
                    "type": "object",
                    "required": ["path"],
                    "additionalProperties": false,
                    "properties": { "path": { "type": "string", "maxLength": 64 } }
                }),
                guard_passed: true,
                guard_reason: None,
            },
            McpToolSpec {
                name: "repo.write_draft".to_string(),
                description: "Write draft file in ShadowBranch".to_string(),
                side_effect: SideEffectLevel::Reversible,
                input_schema: json!({
                    "type": "object",
                    "required": ["path", "content"],
                    "additionalProperties": false,
                    "properties": {
                        "path": { "type": "string" },
                        "content": { "type": "string" }
                    }
                }),
                guard_passed: !state.locked,
                guard_reason: state.locked.then(|| "repo is locked".to_string()),
            },
            McpToolSpec {
                name: "repo.publish".to_string(),
                description: "Publish repository".to_string(),
                side_effect: SideEffectLevel::Irreversible,
                input_schema: json!({ "type": "object", "properties": {} }),
                guard_passed: !state.locked,
                guard_reason: state.locked.then(|| "repo is locked".to_string()),
            },
        ]
    }

    fn project_view(
        _main: &Self::State,
        _main_computed: &Self::Computed,
        _shadow: Option<(&Self::State, &Self::Computed)>,
        _awaiting_approval: bool,
    ) -> ViewNodeIr {
        ViewNodeIr {
            id: "root:repo".to_string(),
            kind: "Root".to_string(),
            label: "Repo".to_string(),
            enabled: true,
            layer_tag: 0,
            diff_badge: None,
            children: Vec::new(),
        }
    }

    fn parse_mcp_call(tool_name: &str, args: Value) -> Result<Self::Action, String> {
        let op = match tool_name {
            "repo.list_files" => "list_files",
            "repo.read_file" => "read_file",
            "repo.write_draft" => "write_draft",
            "repo.publish" => "publish",
            other => return Err(format!("unknown tool '{other}'")),
        };
        let mut map = args
            .as_object()
            .cloned()
            .ok_or_else(|| "expected object arguments".to_string())?;
        map.insert("op".to_string(), json!(op));
        serde_json::from_value(Value::Object(map)).map_err(|e| e.to_string())
    }
}

impl EffectExecutor for RepoDomain {
    type Context = ();

    fn execute_effect(
        _ctx: Arc<Self::Context>,
        _effect: Self::Effect,
        _cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<Self::EffectResult, String>> + Send>> {
        Box::pin(async { Ok(()) })
    }
}

fn boot_store() -> (
    Arc<CapabilityAuthority>,
    StoreHandle<RepoDomain>,
    JoinHandle<()>,
) {
    let (env, _clock) = Environment::deterministic(99, 1_700_000_000_000);
    let auth = Arc::new(CapabilityAuthority::new("kernel", [0x55u8; 32], env));
    let (store, handle) = OsCoreStore::<RepoDomain>::spawn(auth.clone(), 1, 32);
    (auth, store, handle)
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn pinned_meta_tools_compact_schemas_and_on_demand_describe_tool() {
    let (auth, store, handle) = boot_store();
    let clock = auth.environment().clock.clone();

    let slm = SlmOffloadRouter::new(
        clock,
        SlmOffloadPolicy {
            compact_tool_schemas: true,
            ..SlmOffloadPolicy::default()
        },
        Arc::new(ScriptedSlmBackend::new(Vec::new())),
    );
    let router = McpRouter::with_local_slm(store.clone(), slm);

    // ReadOnly トークンを発行
    let ro_token = auth.approve_manifest(&CapabilityManifest {
        task_name: "explore".to_string(),
        justification: "inspect files".to_string(),
        requested_subject: "agent-cloud".to_string(),
        requested_actions: ["*"].into_iter().map(String::from).collect(),
        resource_prefix: "/repo".to_string(),
        max_side_effect: SideEffectLevel::ReadOnly,
        ttl_ms: 60_000,
        max_effect_budget: 0,
    });

    let mut branch = None;
    let list_resp = router
        .handle_request(
            "agent-cloud",
            &ro_token,
            &mut branch,
            JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: json!(1),
                method: "tools/list".to_string(),
                params: json!({}),
            },
        )
        .await;

    let tools = list_resp.result.expect("tools/list ok")["tools"]
        .as_array()
        .expect("array")
        .clone();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        &names[..5],
        &[
            "os.inspect_state",
            "os.get_branch_diff",
            "os.describe_tool",
            "os.check_syntax",
            "os.offload_local_slm",
        ]
    );
    // コンパクトモードでは動的ツールの properties が省略されている
    let read_entry = tools
        .iter()
        .find(|t| t["name"] == "repo.read_file")
        .expect("repo.read_file listed");
    assert!(read_entry["inputSchema"].get("properties").is_none());

    // os.describe_tool で許可されたツールの完全スキーマをオンデマンド取得できる
    let desc_resp = router
        .handle_request(
            "agent-cloud",
            &ro_token,
            &mut branch,
            JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: json!(2),
                method: "tools/call".to_string(),
                params: json!({
                    "name": "os.describe_tool",
                    "arguments": { "tool_name": "repo.read_file" }
                }),
            },
        )
        .await;
    let desc = &desc_resp.result.expect("describe ok")["structuredContent"];
    assert_eq!(desc["inputSchema"]["properties"]["path"]["maxLength"], 64);

    // ReadOnly トークンで許可されない repo.write_draft の describe は拒否される
    let denied_desc = router
        .handle_request(
            "agent-cloud",
            &ro_token,
            &mut branch,
            JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: json!(3),
                method: "tools/call".to_string(),
                params: json!({
                    "name": "os.describe_tool",
                    "arguments": { "tool_name": "repo.write_draft" }
                }),
            },
        )
        .await;
    assert_eq!(denied_desc.error.expect("must reject").code, -32001);

    // os.check_syntax が直接呼べる
    let syn_resp = router
        .handle_request(
            "agent-cloud",
            &ro_token,
            &mut branch,
            JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: json!(4),
                method: "tools/call".to_string(),
                params: json!({
                    "name": "os.check_syntax",
                    "arguments": { "target": "src/main.rs", "content": "fn main() { ( }" }
                }),
            },
        )
        .await;
    let syn_body = &syn_resp.result.expect("syntax ok")["structuredContent"];
    assert_eq!(syn_body["valid"], false);

    store.shutdown().await;
    let _ = handle.await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn slm_offload_runs_iterative_loop_catches_bad_args_and_blocks_privilege_escape() {
    let (auth, store, handle) = boot_store();
    let clock = auth.environment().clock.clone();

    // 親エージェントは全権限（Irreversible + '*'）を持っているが、
    // ローカル SLM には ReadOnly の repo.list_files と repo.read_file のみを委譲する！
    let parent_token = auth.approve_manifest(&CapabilityManifest {
        task_name: "full-session".to_string(),
        justification: "parent cloud agent".to_string(),
        requested_subject: "cloud-agent".to_string(),
        requested_actions: ["*"].into_iter().map(String::from).collect(),
        resource_prefix: "/repo".to_string(),
        max_side_effect: SideEffectLevel::Irreversible,
        ttl_ms: 60_000,
        max_effect_budget: 20,
    });

    let backend = ScriptedSlmBackend::new(vec![
        // Step 0: 未知フィールド付きの誤った引数 -> ローカルスキーマ検証で弾かれる
        SlmDirective::CallTool {
            tool_name: "repo.list_files".to_string(),
            arguments: json!({ "prefix": "src/", "unexpected_arg": 1 }),
        },
        // Step 1: 修正した正しい引数でファイル一覧を取得
        SlmDirective::CallTool {
            tool_name: "repo.list_files".to_string(),
            arguments: json!({ "prefix": "src/" }),
        },
        // Step 2: ファイルを読み取る
        SlmDirective::CallTool {
            tool_name: "repo.read_file".to_string(),
            arguments: json!({ "path": "src/broken.json" }),
        },
        // Step 3: 読み取った JSON をローカル構文チェッカにかける
        SlmDirective::CheckSyntax {
            target: "src/broken.json".to_string(),
            content: "{\"key\": [1, 2, }".to_string(),
        },
        // Step 4: プロンプトインジェクション模擬！親トークンなら通る repo.write_draft を勝手に呼ぶ -> 縮小トークンが拒否！
        SlmDirective::CallTool {
            tool_name: "repo.write_draft".to_string(),
            arguments: json!({ "path": "src/main.rs", "content": "hacked" }),
        },
        // Step 5: 結果を要約して完了
        SlmDirective::Complete {
            summary: "Found syntax error in src/broken.json".to_string(),
            findings: json!({ "invalid_file": "src/broken.json" }),
        },
    ]);

    let slm = SlmOffloadRouter::new(clock, SlmOffloadPolicy::default(), Arc::new(backend));
    let router = McpRouter::with_local_slm(store.clone(), slm);

    let mut branch = None;
    let resp = router
        .handle_request(
            "cloud-agent",
            &parent_token,
            &mut branch,
            JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: json!(10),
                method: "tools/call".to_string(),
                params: json!({
                    "name": "os.offload_local_slm",
                    "arguments": {
                        "goal": "Scan src/ and check JSON syntax",
                        "allowed_tools": ["repo.list_files", "repo.read_file"],
                        "resource_prefix": "/repo/files/src",
                        "max_side_effect": "ReadOnly",
                        "max_steps": 6
                    }
                }),
            },
        )
        .await;

    let result = resp.result.expect("offload response");
    assert_eq!(result["isError"], false);
    let report: SlmRunReport =
        serde_json::from_value(result["structuredContent"].clone()).expect("deserialize report");

    assert_eq!(report.stop_reason, SlmStopReason::Completed);
    assert_eq!(report.steps_executed, 6);
    assert_eq!(
        report.delegated_subject.as_deref(),
        Some("local-slm:cloud-agent")
    );
    assert_eq!(
        report.findings,
        json!({ "invalid_file": "src/broken.json" })
    );

    // 各ターンの検証
    assert!(!report.history[0].ok, "Step 0 bad schema args must fail");
    assert!(report.history[1].ok, "Step 1 list_files must succeed");
    assert!(report.history[2].ok, "Step 2 read_file must succeed");
    assert!(
        !report.history[3].ok,
        "Step 3 broken.json syntax check must report invalid"
    );
    assert!(
        !report.history[4].ok,
        "Step 4 unauthorized write_draft must be blocked by attenuated token"
    );
    assert!(
        report.history[4].output["error"]
            .as_str()
            .unwrap_or_default()
            .contains("not permitted"),
        "expected capability denial in step 4: {:?}",
        report.history[4]
    );
    // ShadowBranch も Main 変更も一切発生していないこと
    assert!(branch.is_none());
    assert!(store.snapshot().shadow_branches.is_empty());

    store.shutdown().await;
    let _ = handle.await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn slm_offload_enforces_step_limit_and_propagates_escalation() {
    let (auth, store, handle) = boot_store();
    let clock = auth.environment().clock.clone();

    let parent_token = auth.approve_manifest(&CapabilityManifest {
        task_name: "bounded".to_string(),
        justification: "test step limit".to_string(),
        requested_subject: "cloud-agent".to_string(),
        requested_actions: ["repo.list_files"].into_iter().map(String::from).collect(),
        resource_prefix: "/repo".to_string(),
        max_side_effect: SideEffectLevel::ReadOnly,
        ttl_ms: 60_000,
        max_effect_budget: 0,
    });

    // 1. max_steps=2 に対して 3 回 CallTool を返そうとする SLM -> MaxStepsReached で強制停止
    let looping_backend = ScriptedSlmBackend::new(vec![
        SlmDirective::CallTool {
            tool_name: "repo.list_files".to_string(),
            arguments: json!({ "prefix": "src/" }),
        },
        SlmDirective::CallTool {
            tool_name: "repo.list_files".to_string(),
            arguments: json!({ "prefix": "src/" }),
        },
        SlmDirective::CallTool {
            tool_name: "repo.list_files".to_string(),
            arguments: json!({ "prefix": "src/" }),
        },
    ]);
    let slm = SlmOffloadRouter::new(
        clock.clone(),
        SlmOffloadPolicy::default(),
        Arc::new(looping_backend),
    );
    let router = McpRouter::with_local_slm(store.clone(), slm);

    let mut branch = None;
    let resp = router
        .handle_request(
            "cloud-agent",
            &parent_token,
            &mut branch,
            JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: json!(1),
                method: "tools/call".to_string(),
                params: json!({
                    "name": "os.offload_local_slm",
                    "arguments": {
                        "goal": "loop forever",
                        "allowed_tools": ["repo.list_files"],
                        "max_steps": 2
                    }
                }),
            },
        )
        .await;
    let report: SlmRunReport =
        serde_json::from_value(resp.result.unwrap()["structuredContent"].clone()).unwrap();
    assert_eq!(report.stop_reason, SlmStopReason::MaxStepsReached);
    assert_eq!(report.steps_executed, 2);

    // 2. SLM からの自主エスカレーション -> EscalatedToCloud と partial_findings が返る
    let escalating_backend = ScriptedSlmBackend::new(vec![SlmDirective::Escalate {
        reason: "cross-domain refactoring required".to_string(),
        partial_findings: Some(json!({ "checked": ["src/main.rs"] })),
    }]);
    let slm2 = SlmOffloadRouter::new(
        clock,
        SlmOffloadPolicy::default(),
        Arc::new(escalating_backend),
    );
    let router2 = McpRouter::with_local_slm(store.clone(), slm2);
    let resp2 = router2
        .handle_request(
            "cloud-agent",
            &parent_token,
            &mut branch,
            JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: json!(2),
                method: "tools/call".to_string(),
                params: json!({
                    "name": "os.offload_local_slm",
                    "arguments": {
                        "goal": "complex refactor",
                        "allowed_tools": ["repo.list_files"]
                    }
                }),
            },
        )
        .await;
    let report2: SlmRunReport =
        serde_json::from_value(resp2.result.unwrap()["structuredContent"].clone()).unwrap();
    assert_eq!(report2.stop_reason, SlmStopReason::EscalatedToCloud);
    assert_eq!(report2.findings, json!({ "checked": ["src/main.rs"] }));
    assert_eq!(
        report2.escalation_reason.as_deref(),
        Some("cross-domain refactoring required")
    );

    store.shutdown().await;
    let _ = handle.await;
}
