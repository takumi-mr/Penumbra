use penumbra_capability::{CapabilityToken, SideEffectLevel};
use penumbra_core::core_types::StateDomain;
use penumbra_core::runtime_model::{BranchId, DispatchOutcome};
use penumbra_store::StoreHandle;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// JSON-RPC 2.0 リクエスト（MCP 準拠）。
#[derive(Debug, Clone, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    #[serde(default)]
    pub id: Value,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

/// JSON-RPC 2.0 レスポンス。
#[derive(Debug, Clone, Serialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: &'static str,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

#[derive(Debug, Clone, Serialize)]
pub struct JsonRpcError {
    pub code: i32,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// 第3層：MCP ルーター（Policy Enforcement Point）。
/// - `ArcSwap` によるロックフリー読取と、`CapabilityToken` + `#[guard]` に連動した動的ツールフィルタリング
/// - KV キャッシュ固定化のため、先頭に不変の OS メタツールを固定配置し、後段に動的ツールを並べる
/// - JSON-RPC 2.0（stdio およびインプロセス呼び出し）の両方をサポート
pub struct McpRouter<D: StateDomain> {
    store: StoreHandle<D>,
}

impl<D: StateDomain> std::fmt::Debug for McpRouter<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpRouter")
            .field("domain", &D::domain_name())
            .finish_non_exhaustive()
    }
}

impl<D: StateDomain> Clone for McpRouter<D> {
    fn clone(&self) -> Self {
        Self {
            store: self.store.clone(),
        }
    }
}

impl<D: StateDomain> McpRouter<D> {
    pub fn new(store: StoreHandle<D>) -> Self {
        Self { store }
    }

    /// 単一の JSON-RPC 2.0 MCP リクエストを処理する。
    pub async fn handle_request(
        &self,
        agent_id: &str,
        token: &CapabilityToken,
        active_branch: &mut Option<BranchId>,
        req: JsonRpcRequest,
    ) -> JsonRpcResponse {
        let id = req.id.clone();
        match req.method.as_str() {
            "initialize" => ok_response(
                id,
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {
                        "tools": { "listChanged": true },
                        "resources": { "subscribe": false }
                    },
                    "serverInfo": {
                        "name": format!("penumbra-os-mcp/{}", D::domain_name()),
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
            ),

            "tools/list" => {
                // KVキャッシュ最適化: 先頭に不変のOSコアメタツールを固定配置
                let mut tools = vec![
                    json!({
                        "name": "os.inspect_state",
                        "description": "[Pinned Meta-Tool] Read current immutable state snapshot (lock-free).",
                        "x-side-effect": SideEffectLevel::ReadOnly.as_str(),
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "include_shadow": { "type": "boolean" }
                            }
                        }
                    }),
                    json!({
                        "name": "os.get_branch_diff",
                        "description": "[Pinned Meta-Tool] Inspect pending semantic diff in the current ShadowBranch.",
                        "x-side-effect": SideEffectLevel::ReadOnly.as_str(),
                        "inputSchema": { "type": "object", "properties": {} }
                    }),
                ];

                // CapabilityToken と現在状態の #[guard] に基づく動的ツールフィルタリング
                let dynamic_tools = self
                    .store
                    .read_view()
                    .active_mcp_tools(token, *active_branch);

                for spec in dynamic_tools {
                    tools.push(json!({
                        "name": spec.name,
                        "description": spec.description,
                        "x-side-effect": spec.side_effect.as_str(),
                        "inputSchema": spec.input_schema,
                    }));
                }

                ok_response(id, json!({ "tools": tools }))
            }

            "tools/call" => {
                let Some(tool_name) = req.params.get("name").and_then(|v| v.as_str()) else {
                    return err_response(id, -32602, "missing params.name", None);
                };
                let args = req
                    .params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));

                // 固定メタツールの処理（ロックフリー経路）
                if tool_name == "os.inspect_state" {
                    let snap = self.store.read_view().snapshot();
                    let include_shadow = args
                        .get("include_shadow")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    let shadow = if include_shadow {
                        active_branch
                            .and_then(|bid| snap.shadow_branches.get(&bid))
                            .map(|b| {
                                json!({
                                    "branch_id": b.branch_id,
                                    "base_revision": b.base_revision.0,
                                    "status": b.status,
                                    "draft_state": b.draft_state,
                                    "draft_computed": b.draft_computed,
                                    "diff": b.diff,
                                })
                            })
                    } else {
                        None
                    };
                    let payload = json!({
                        "domain": D::domain_name(),
                        "revision": snap.revision.0,
                        "main_state": snap.main_state,
                        "main_computed": snap.main_computed,
                        "shadow_branch": shadow,
                    });
                    return ok_response(
                        id,
                        json!({
                            "content": [{ "type": "text", "text": payload.to_string() }],
                            "structuredContent": payload,
                            "isError": false
                        }),
                    );
                }

                if tool_name == "os.get_branch_diff" {
                    let snap = self.store.read_view().snapshot();
                    let payload = match active_branch.and_then(|bid| snap.shadow_branches.get(&bid))
                    {
                        Some(b) => json!({
                            "branch_id": b.branch_id,
                            "status": b.status,
                            "diff": b.diff,
                            "awaiting_approval": b.pending_effect.as_ref().map(|p| json!({
                                "effect_id": p.effect_id,
                                "risk_score": p.risk_score,
                                "summary": p.summary,
                            }))
                        }),
                        None => json!({ "branch_id": null, "diff": { "entries": [] } }),
                    };
                    return ok_response(
                        id,
                        json!({
                            "content": [{ "type": "text", "text": payload.to_string() }],
                            "structuredContent": payload,
                            "isError": false
                        }),
                    );
                }

                // ドメインツールのパース＆OsCoreStoreへのディスパッチ
                let action = match D::parse_mcp_call(tool_name, args) {
                    Ok(act) => act,
                    Err(e) => {
                        return err_response(
                            id,
                            -32602,
                            &format!("invalid tool arguments: {e}"),
                            None,
                        );
                    }
                };

                match self
                    .store
                    .dispatch_agent(agent_id, token.clone(), *active_branch, action)
                    .await
                {
                    Ok(outcome) => {
                        match &outcome {
                            DispatchOutcome::IsolatedInShadow { branch_id, .. }
                            | DispatchOutcome::AwaitingApproval { branch_id, .. } => {
                                *active_branch = Some(*branch_id);
                            }
                            _ => {}
                        }
                        let payload = serde_json::to_value(&outcome).unwrap_or(Value::Null);
                        ok_response(
                            id,
                            json!({
                                "content": [{ "type": "text", "text": payload.to_string() }],
                                "structuredContent": payload,
                                "isError": false
                            }),
                        )
                    }
                    Err(err) => err_response(id, -32001, &err.to_string(), None),
                }
            }

            "resources/list" => {
                let d = D::domain_name();
                ok_response(
                    id,
                    json!({
                        "resources": [
                            { "uri": format!("penumbra://{d}/state/main"), "name": "Main Immutable State", "mimeType": "application/json" },
                            { "uri": format!("penumbra://{d}/state/shadow"), "name": "Active ShadowBranch", "mimeType": "application/json" },
                            { "uri": format!("penumbra://{d}/view/ir"), "name": "Dual-Projected ViewNodeIR", "mimeType": "application/json" }
                        ]
                    }),
                )
            }

            "resources/read" => {
                let Some(uri) = req.params.get("uri").and_then(|v| v.as_str()) else {
                    return err_response(id, -32602, "missing params.uri", None);
                };
                let d = D::domain_name();
                let view = self.store.read_view();
                let snap = view.snapshot();

                let body = if uri == format!("penumbra://{d}/state/main") {
                    json!({
                        "revision": snap.revision.0,
                        "state": snap.main_state,
                        "computed": snap.main_computed
                    })
                } else if uri == format!("penumbra://{d}/state/shadow") {
                    let shadow = active_branch.and_then(|id| snap.shadow_branches.get(&id));
                    json!({ "shadow": shadow })
                } else if uri == format!("penumbra://{d}/view/ir") {
                    serde_json::to_value(view.project_view()).unwrap_or(Value::Null)
                } else {
                    return err_response(id, -32004, &format!("unknown resource URI: {uri}"), None);
                };

                ok_response(
                    id,
                    json!({
                        "contents": [{
                            "uri": uri,
                            "mimeType": "application/json",
                            "text": body.to_string()
                        }]
                    }),
                )
            }

            other => err_response(id, -32601, &format!("method not found: {other}"), None),
        }
    }

    /// 外部 LLM クライアントと標準入出力（NDJSON）で接続する MCP サーバーを起動する。
    pub async fn serve_stdio(
        &self,
        agent_id: String,
        token: CapabilityToken,
    ) -> std::io::Result<()> {
        let stdin = tokio::io::stdin();
        let mut stdout = tokio::io::stdout();
        let mut reader = BufReader::new(stdin).lines();
        let mut active_branch: Option<BranchId> = None;

        while let Some(line) = reader.next_line().await? {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let response = match serde_json::from_str::<JsonRpcRequest>(trimmed) {
                Ok(req) => {
                    self.handle_request(&agent_id, &token, &mut active_branch, req)
                        .await
                }
                Err(e) => err_response(Value::Null, -32700, &format!("parse error: {e}"), None),
            };
            let out = serde_json::to_string(&response).unwrap_or_default();
            stdout.write_all(out.as_bytes()).await?;
            stdout.write_all(b"\n").await?;
            stdout.flush().await?;
        }
        Ok(())
    }
}

fn ok_response(id: Value, result: Value) -> JsonRpcResponse {
    JsonRpcResponse {
        jsonrpc: "2.0",
        id,
        result: Some(result),
        error: None,
    }
}

fn err_response(id: Value, code: i32, message: &str, data: Option<Value>) -> JsonRpcResponse {
    JsonRpcResponse {
        jsonrpc: "2.0",
        id,
        result: None,
        error: Some(JsonRpcError {
            code,
            message: message.to_string(),
            data,
        }),
    }
}
