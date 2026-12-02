//! 単一 Capability 内の反復探索・構文チェックをローカル軽量 SLM へオフロードするルーター機構（ADR-0075）。
//!
//! - `plan_offload` は純粋関数として親の `CapabilityToken` から縮小委譲（Macaroon `attenuate`）した
//!   SLM 専用トークンを導出し、不可逆操作・ワイルドカード権限・スコープ上限超過をクラウドへエスカレーションする。
//! - `SlmOffloadRouter` は縮小済みトークンと `SyntaxChecker` の下で最大 `max_steps` 回の反復ループを
//!   インプロセス実行し、クラウド LLM との往復遅延（RTT）と中間コンテキスト消費を排除する。

use crate::syntax::{BuiltinSyntaxChecker, SyntaxChecker, validate_tool_arguments};
use penumbra_capability::env::Clock;
use penumbra_capability::{CapabilityToken, Caveat, SideEffectLevel};
use penumbra_core::core_types::{McpToolSpec, StateDomain};
use penumbra_core::runtime_model::{BranchId, DispatchOutcome};
use penumbra_store::StoreHandle;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// ローカル SLM 反復ループの絶対ハード上限（無限ループ `DoS` 防止）。
pub const HARD_MAX_SLM_STEPS: u32 = 32;

const fn default_read_only() -> SideEffectLevel {
    SideEffectLevel::ReadOnly
}

/// ローカル SLM オフロードのガバナンスポリシー。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlmOffloadPolicy {
    /// 1 回のオフロード呼び出しで許容する最大反復ステップ数（`HARD_MAX_SLM_STEPS` 以下にクランプ）。
    pub max_steps: u32,
    /// 単一 Capability スコープとして一度にローカル SLM へ委譲できるツール数の上限。
    pub max_allowed_tools: usize,
    /// 派生トークンへ付与する最大有効期間（ミリ秒）。
    pub max_ttl_ms: u64,
    /// `SideEffectLevel::Reversible`（`ShadowBranch` 隔離ドラフト）のオフロードを許可するか。
    /// `false`（既定）の場合は `ReadOnly` 探索のみ許可。`Irreversible` は設定にかかわらず常に拒否される。
    pub allow_reversible_drafts: bool,
    /// `tools/list` の動的ツール一覧から詳細プロパティ定義を省略し、`os.describe_tool` でオンデマンド取得させるか。
    pub compact_tool_schemas: bool,
}

impl Default for SlmOffloadPolicy {
    fn default() -> Self {
        Self {
            max_steps: 8,
            max_allowed_tools: 2,
            max_ttl_ms: 30_000,
            allow_reversible_drafts: false,
            compact_tool_schemas: false,
        }
    }
}

/// 親エージェント（または MCP `os.offload_local_slm`）からのローカルオフロード要求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlmOffloadRequest {
    /// ローカル SLM に達成させる反復探索・検証ゴール。
    pub goal: String,
    /// ローカル SLM に許可する明示的ツール名集合（ワイルドカード `"*"` は不可）。
    pub allowed_tools: BTreeSet<String>,
    /// 対象リソースをさらに絞り込むプレフィックス（省略時は親トークンのプレフィックスを維持）。
    #[serde(default)]
    pub resource_prefix: Option<String>,
    /// 要求する副作用上限（既定は `ReadOnly`）。
    #[serde(default = "default_read_only")]
    pub max_side_effect: SideEffectLevel,
    /// 要求ステップ上限（省略時はポリシーの `max_steps`）。
    #[serde(default)]
    pub max_steps: Option<u32>,
}

/// 純粋ルーティング判定の結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteDecision {
    /// 単一 Capability 縮小トークンを用いてローカル SLM で実行可能。
    LocalSlm {
        attenuated_token: CapabilityToken,
        slm_subject: String,
        effective_max_steps: u32,
    },
    /// ローカル SLM の権限・複雑度境界を超えるため、クラウド（親 LLM）へエスカレーション。
    EscalateToCloud { reason: String },
}

/// オフロード要求を純粋・決定論的に検証し、ローカル SLM 用の縮小 `CapabilityToken` を導出する。
#[must_use]
pub fn plan_offload(
    caller_subject: &str,
    parent_token: &CapabilityToken,
    req: &SlmOffloadRequest,
    policy: &SlmOffloadPolicy,
    now_ms: u64,
) -> RouteDecision {
    if req.goal.trim().is_empty() {
        return RouteDecision::EscalateToCloud {
            reason: "offload goal must not be empty".to_string(),
        };
    }

    let parent_grant = parent_token.effective_grant_unchecked();
    if now_ms > parent_grant.expires_at_ms {
        return RouteDecision::EscalateToCloud {
            reason: format!(
                "parent capability token expired at {}ms (now: {now_ms}ms)",
                parent_grant.expires_at_ms
            ),
        };
    }

    // 不変条件 §0.4: 不可逆操作は絶対にローカル SLM へ委譲しない
    if req.max_side_effect == SideEffectLevel::Irreversible {
        return RouteDecision::EscalateToCloud {
            reason: "irreversible actions cannot be offloaded to the local SLM".to_string(),
        };
    }

    if req.max_side_effect == SideEffectLevel::Reversible && !policy.allow_reversible_drafts {
        return RouteDecision::EscalateToCloud {
            reason: "reversible draft mutations are disabled by SlmOffloadPolicy".to_string(),
        };
    }

    // 不変条件 §0.1: ワイルドカード委譲を禁止し、単一 Capability スコープ内の明示ツールに限定する
    if req.allowed_tools.contains("*") {
        return RouteDecision::EscalateToCloud {
            reason: "wildcard '*' tool permission cannot be delegated to the local SLM".to_string(),
        };
    }

    if req.allowed_tools.len() > policy.max_allowed_tools {
        return RouteDecision::EscalateToCloud {
            reason: format!(
                "requested {} tools, exceeding single-capability local SLM limit of {}",
                req.allowed_tools.len(),
                policy.max_allowed_tools
            ),
        };
    }

    let policy_cap = policy.max_steps.clamp(1, HARD_MAX_SLM_STEPS);
    let effective_max_steps = match req.max_steps {
        Some(0) => {
            return RouteDecision::EscalateToCloud {
                reason: "max_steps must be at least 1".to_string(),
            };
        }
        Some(requested) if requested > policy_cap => {
            return RouteDecision::EscalateToCloud {
                reason: format!(
                    "requested max_steps ({requested}) exceeds policy limit ({policy_cap})"
                ),
            };
        }
        Some(requested) => requested,
        None => policy_cap,
    };

    let slm_subject = format!("local-slm:{caller_subject}");
    let target_expiry = parent_grant
        .expires_at_ms
        .min(now_ms.saturating_add(policy.max_ttl_ms));
    let target_budget = match req.max_side_effect {
        SideEffectLevel::ReadOnly => 0,
        SideEffectLevel::Reversible => parent_grant.max_effect_budget.min(effective_max_steps),
        SideEffectLevel::Irreversible => unreachable!("checked above"),
    };

    let mut caveats = vec![
        Caveat::BoundSubject(slm_subject.clone()),
        Caveat::MaxSideEffect(req.max_side_effect),
        Caveat::ExpiresAtMs(target_expiry),
        Caveat::MaxEffectBudget(target_budget),
        Caveat::AllowedActions(req.allowed_tools.clone()),
    ];
    if let Some(prefix) = &req.resource_prefix {
        caveats.push(Caveat::ResourcePrefix(prefix.clone()));
    }

    let mut derived = parent_token.clone();
    for caveat in caveats {
        match derived.attenuate(caveat) {
            Ok(next) => derived = next,
            Err(err) => {
                return RouteDecision::EscalateToCloud {
                    reason: format!("capability attenuation rejected: {err}"),
                };
            }
        }
    }

    RouteDecision::LocalSlm {
        attenuated_token: derived,
        slm_subject,
        effective_max_steps,
    }
}

/// ローカル SLM の 1 ターン分の実行記録。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlmTurnRecord {
    pub step_index: u32,
    pub action_kind: String,
    pub target: String,
    pub ok: bool,
    pub output: Value,
}

/// 各反復ステップで `LocalSlmBackend` に渡される観測コンテキスト。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlmStepInput {
    pub goal: String,
    pub step_index: u32,
    pub max_steps: u32,
    /// 縮小済み `CapabilityToken` と現在の `#[guard]` の両方を通過したツール群。
    pub permitted_tools: Vec<McpToolSpec>,
    pub history: Vec<SlmTurnRecord>,
}

/// ローカル SLM が 1 ステップで返す次アクション指示。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "directive", rename_all = "snake_case")]
pub enum SlmDirective {
    /// 許可された MCP ツール（または `os.inspect_state`）をローカル呼び出しする。
    CallTool {
        tool_name: String,
        #[serde(default)]
        arguments: Value,
    },
    /// ローカル `SyntaxChecker` でソース・JSON の構文を検査する。
    CheckSyntax { target: String, content: String },
    /// 探索・検証が完了したため、要約と構造化結果を親エージェントへ返す。
    Complete {
        summary: String,
        #[serde(default)]
        findings: Value,
    },
    /// 単一 Capability では解決不能または高リスクと判断し、クラウド LLM へエスカレーションする。
    Escalate {
        reason: String,
        #[serde(default)]
        partial_findings: Option<Value>,
    },
}

/// OS 常駐の軽量ローカル SLM 推論バックエンドの抽象契約。
pub trait LocalSlmBackend: Send + Sync + fmt::Debug {
    fn next_directive<'a>(
        &'a self,
        input: &'a SlmStepInput,
    ) -> Pin<Box<dyn Future<Output = Result<SlmDirective, String>> + Send + 'a>>;
}

/// 決定論的なテスト・ルールベース検証向けの固定シーケンス SLM バックエンド。
#[derive(Debug, Clone)]
pub struct ScriptedSlmBackend {
    directives: Vec<SlmDirective>,
}

impl ScriptedSlmBackend {
    #[must_use]
    pub fn new(directives: Vec<SlmDirective>) -> Self {
        Self { directives }
    }
}

impl LocalSlmBackend for ScriptedSlmBackend {
    fn next_directive<'a>(
        &'a self,
        input: &'a SlmStepInput,
    ) -> Pin<Box<dyn Future<Output = Result<SlmDirective, String>> + Send + 'a>> {
        Box::pin(async move {
            let idx = input.step_index as usize;
            self.directives
                .get(idx)
                .cloned()
                .ok_or_else(|| format!("scripted SLM ran out of directives at step {idx}"))
        })
    }
}

/// ローカル SLM 反復実行の終了理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlmStopReason {
    Completed,
    EscalatedToCloud,
    PolicyRejected,
    MaxStepsReached,
    BackendError,
}

/// ローカル SLM オフロード実行の構造化レポート。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlmRunReport {
    pub stop_reason: SlmStopReason,
    pub steps_executed: u32,
    pub delegated_subject: Option<String>,
    pub summary: String,
    pub findings: Value,
    pub escalation_reason: Option<String>,
    pub active_branch: Option<BranchId>,
    pub history: Vec<SlmTurnRecord>,
}

/// `McpRouter` に装着されるローカル SLM オフロードランナー。
#[derive(Clone)]
pub struct SlmOffloadRouter {
    clock: Arc<dyn Clock>,
    policy: SlmOffloadPolicy,
    backend: Arc<dyn LocalSlmBackend>,
    syntax_checker: Arc<dyn SyntaxChecker>,
}

impl fmt::Debug for SlmOffloadRouter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SlmOffloadRouter")
            .field("policy", &self.policy)
            .field("backend", &self.backend)
            .field("syntax_checker", &self.syntax_checker)
            .finish_non_exhaustive()
    }
}

impl SlmOffloadRouter {
    #[must_use]
    pub fn new(
        clock: Arc<dyn Clock>,
        policy: SlmOffloadPolicy,
        backend: Arc<dyn LocalSlmBackend>,
    ) -> Self {
        Self {
            clock,
            policy,
            backend,
            syntax_checker: Arc::new(BuiltinSyntaxChecker),
        }
    }

    #[must_use]
    pub fn with_syntax_checker(mut self, checker: Arc<dyn SyntaxChecker>) -> Self {
        self.syntax_checker = checker;
        self
    }

    #[must_use]
    pub fn policy(&self) -> &SlmOffloadPolicy {
        &self.policy
    }

    #[must_use]
    pub fn syntax_checker(&self) -> &dyn SyntaxChecker {
        self.syntax_checker.as_ref()
    }

    /// 親トークンを単一 Capability へ縮小した上で、ローカル SLM の反復探索・検証ループを実行する。
    pub async fn execute<D: StateDomain>(
        &self,
        store: &StoreHandle<D>,
        caller_subject: &str,
        parent_token: &CapabilityToken,
        active_branch: &mut Option<BranchId>,
        req: SlmOffloadRequest,
    ) -> SlmRunReport {
        let now_ms = self.clock.now_ms();
        let (slm_token, slm_subject, max_steps) =
            match plan_offload(caller_subject, parent_token, &req, &self.policy, now_ms) {
                RouteDecision::LocalSlm {
                    attenuated_token,
                    slm_subject,
                    effective_max_steps,
                } => (attenuated_token, slm_subject, effective_max_steps),
                RouteDecision::EscalateToCloud { reason } => {
                    return SlmRunReport {
                        stop_reason: SlmStopReason::PolicyRejected,
                        steps_executed: 0,
                        delegated_subject: None,
                        summary: "Offload request must be handled by the cloud LLM".to_string(),
                        findings: Value::Null,
                        escalation_reason: Some(reason),
                        active_branch: *active_branch,
                        history: Vec::new(),
                    };
                }
            };

        let mut history = Vec::new();

        for step_index in 0..max_steps {
            let permitted_tools = store
                .read_view()
                .active_mcp_tools(&slm_token, *active_branch);

            let step_input = SlmStepInput {
                goal: req.goal.clone(),
                step_index,
                max_steps,
                permitted_tools: permitted_tools.clone(),
                history: history.clone(),
            };

            let directive = match self.backend.next_directive(&step_input).await {
                Ok(d) => d,
                Err(err) => {
                    return SlmRunReport {
                        stop_reason: SlmStopReason::BackendError,
                        steps_executed: step_index,
                        delegated_subject: Some(slm_subject),
                        summary: "Local SLM backend returned an error".to_string(),
                        findings: Value::Null,
                        escalation_reason: Some(err),
                        active_branch: *active_branch,
                        history,
                    };
                }
            };

            match directive {
                SlmDirective::Complete { summary, findings } => {
                    return SlmRunReport {
                        stop_reason: SlmStopReason::Completed,
                        steps_executed: step_index + 1,
                        delegated_subject: Some(slm_subject),
                        summary,
                        findings,
                        escalation_reason: None,
                        active_branch: *active_branch,
                        history,
                    };
                }
                SlmDirective::Escalate {
                    reason,
                    partial_findings,
                } => {
                    return SlmRunReport {
                        stop_reason: SlmStopReason::EscalatedToCloud,
                        steps_executed: step_index + 1,
                        delegated_subject: Some(slm_subject),
                        summary: "Local SLM escalated task to the cloud LLM".to_string(),
                        findings: partial_findings.unwrap_or(Value::Null),
                        escalation_reason: Some(reason),
                        active_branch: *active_branch,
                        history,
                    };
                }
                SlmDirective::CheckSyntax { target, content } => {
                    let report = self.syntax_checker.check_syntax(&target, &content);
                    let ok = report.valid;
                    let output = serde_json::to_value(&report).unwrap_or(Value::Null);
                    history.push(SlmTurnRecord {
                        step_index,
                        action_kind: "syntax_check".to_string(),
                        target,
                        ok,
                        output,
                    });
                }
                SlmDirective::CallTool {
                    tool_name,
                    arguments,
                } => {
                    let record = self
                        .execute_tool_turn(
                            store,
                            &slm_subject,
                            &slm_token,
                            active_branch,
                            step_index,
                            &permitted_tools,
                            &tool_name,
                            arguments,
                        )
                        .await;
                    history.push(record);
                }
            }
        }

        SlmRunReport {
            stop_reason: SlmStopReason::MaxStepsReached,
            steps_executed: max_steps,
            delegated_subject: Some(slm_subject),
            summary: format!("Local SLM reached step budget ({max_steps}) without completing"),
            findings: Value::Null,
            escalation_reason: Some(format!("exhausted max_steps ({max_steps})")),
            active_branch: *active_branch,
            history,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_tool_turn<D: StateDomain>(
        &self,
        store: &StoreHandle<D>,
        slm_subject: &str,
        slm_token: &CapabilityToken,
        active_branch: &mut Option<BranchId>,
        step_index: u32,
        permitted_tools: &[McpToolSpec],
        tool_name: &str,
        arguments: Value,
    ) -> SlmTurnRecord {
        let normalized_args = if arguments.is_null() {
            json!({})
        } else {
            arguments
        };

        // ロックフリー読取メタツール os.inspect_state は ReadOnly のため常にローカル参照可能
        if tool_name == "os.inspect_state" {
            let now_ms = self.clock.now_ms();
            if now_ms > slm_token.effective_grant_unchecked().expires_at_ms {
                return SlmTurnRecord {
                    step_index,
                    action_kind: "tool_call".to_string(),
                    target: tool_name.to_string(),
                    ok: false,
                    output: json!({ "error": "delegated SLM capability token expired" }),
                };
            }
            let snap = store.read_view().snapshot();
            let shadow = active_branch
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
                });
            return SlmTurnRecord {
                step_index,
                action_kind: "tool_call".to_string(),
                target: tool_name.to_string(),
                ok: true,
                output: json!({
                    "domain": D::domain_name(),
                    "revision": snap.revision.0,
                    "main_state": snap.main_state,
                    "main_computed": snap.main_computed,
                    "shadow_branch": shadow,
                }),
            };
        }

        // スキーマ事前チェック：許可リストにあるツールの場合は input_schema と照合して自己修正用の診断を返す
        if let Some(spec) = permitted_tools.iter().find(|t| t.name == tool_name) {
            let schema_diags = validate_tool_arguments(&spec.input_schema, &normalized_args);
            if !schema_diags.is_empty() {
                return SlmTurnRecord {
                    step_index,
                    action_kind: "tool_call".to_string(),
                    target: tool_name.to_string(),
                    ok: false,
                    output: json!({
                        "error": "tool argument schema validation failed",
                        "diagnostics": schema_diags,
                    }),
                };
            }
        }

        let action = match D::parse_mcp_call(tool_name, normalized_args) {
            Ok(act) => act,
            Err(e) => {
                return SlmTurnRecord {
                    step_index,
                    action_kind: "tool_call".to_string(),
                    target: tool_name.to_string(),
                    ok: false,
                    output: json!({ "error": format!("invalid tool arguments: {e}") }),
                };
            }
        };

        // 必ず縮小済み slm_token と slm_subject で OsCoreStore::dispatch_agent を通過させる
        match store
            .dispatch_agent(slm_subject, slm_token.clone(), *active_branch, action)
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
                SlmTurnRecord {
                    step_index,
                    action_kind: "tool_call".to_string(),
                    target: tool_name.to_string(),
                    ok: true,
                    output: serde_json::to_value(&outcome).unwrap_or(Value::Null),
                }
            }
            Err(err) => SlmTurnRecord {
                step_index,
                action_kind: "tool_call".to_string(),
                target: tool_name.to_string(),
                ok: false,
                output: json!({ "error": err.to_string() }),
            },
        }
    }
}
