//! リファレンスドメイン `WorkspaceDomain`（ADR-0034）。
//!
//! `StateDomain` / `EffectExecutor` / Dual Projection マクロの実用例であり、純粋コアのテストの土台でもある。
//! tokio 以外の重い依存（wgpu・wasmtime・HTTP）を持たないため、Miri で直接検証できる。

use penumbra_capability::SideEffectLevel;
use penumbra_core::core_types::{
    ActionMeta, DiffEntry, DiffKind, McpToolSpec, StateDiff, StateDomain, TransitionOutput,
    ViewNodeIr,
};
use penumbra_store::EffectExecutor;
use penumbra_store::workers::parallel_compute_2;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// リファレンスドメイン：AIネイティブOSのワークスペース／リリース管理ドメイン。
/// - 永続データ構造（`imbl::OrdMap`, `imbl::Vector`）による O(1) フォーク
/// - Rayon による `Computed` の並列計算
/// - `define_dual_actions!` マクロによる UI / MCP ガード条件の単一ソース同時生成
/// - `ReadOnly` / `Reversible` / `Irreversible` の3段階副作用と `CancellationToken` 対応 Effect
#[derive(Debug)]
pub struct WorkspaceDomain;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskItem {
    pub id: String,
    pub title: String,
    pub completed: bool,
    pub priority: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedRelease {
    pub version: String,
    pub note: String,
    pub completed_tasks: usize,
}

/// 永続データ構造で構成された不変状態（構造共有により Clone が O(1)）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceState {
    pub workspace_locked: bool,
    pub release_note: String,
    pub tasks: imbl::OrdMap<String, TaskItem>,
    pub published_releases: imbl::Vector<PublishedRelease>,
}

/// Rayon で並列導出される派生状態（Computed）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceComputed {
    pub total_tasks: usize,
    pub completed_tasks: usize,
    pub remaining_tasks: usize,
    pub high_priority_open: usize,
    pub can_edit: bool,
    pub can_publish_release: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkspaceAction {
    InspectSummary {},
    AddTask {
        id: String,
        title: String,
        priority: u8,
    },
    ToggleTask {
        id: String,
        completed: bool,
    },
    SetReleaseNote {
        note: String,
    },
    SetWorkspaceLock {
        locked: bool,
    },
    PublishRelease {
        version: String,
        target_endpoint: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkspaceEffect {
    DeployRelease {
        version: String,
        note: String,
        completed_tasks: usize,
        target_endpoint: String,
        simulated_delay_ms: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkspaceEffectResult {
    ReleasePublished(PublishedRelease),
}

// Dual Projection マクロ：
// UI のボタン enabled と MCP の active_mcp_tools の guard が全く同一の AST 式から生成される。
penumbra_ui_macros::define_dual_actions! {
    module: dual_generated,
    state: WorkspaceState,
    computed: WorkspaceComputed,
    action: WorkspaceAction,
    actions: {
        InspectSummary {
            tool: "workspace.inspect_summary",
            label: "Inspect Summary",
            description: "Read-only summary of workspace tasks and release readiness.",
            side_effect: SideEffectLevel::ReadOnly,
            guard: true,
            guard_reason: "always allowed",
            schema: json!({ "type": "object", "properties": {} }),
        },
        AddTask {
            tool: "workspace.add_task",
            label: "Add Task",
            description: "Add or update a task inside the workspace (Reversible, isolated in ShadowBranch).",
            side_effect: SideEffectLevel::Reversible,
            guard: computed.can_edit,
            guard_reason: "workspace is currently locked",
            schema: json!({
                "type": "object",
                "required": ["id", "title"],
                "properties": {
                    "id": { "type": "string" },
                    "title": { "type": "string" },
                    "priority": { "type": "integer", "minimum": 1, "maximum": 5 }
                }
            }),
        },
        ToggleTask {
            tool: "workspace.toggle_task",
            label: "Toggle Task",
            description: "Mark a workspace task as completed or open (Reversible).",
            side_effect: SideEffectLevel::Reversible,
            guard: computed.can_edit && computed.total_tasks > 0,
            guard_reason: "workspace is locked or has no tasks",
            schema: json!({
                "type": "object",
                "required": ["id", "completed"],
                "properties": {
                    "id": { "type": "string" },
                    "completed": { "type": "boolean" }
                }
            }),
        },
        SetReleaseNote {
            tool: "workspace.set_release_note",
            label: "Edit Release Note",
            description: "Update the release note draft (Reversible).",
            side_effect: SideEffectLevel::Reversible,
            guard: computed.can_edit,
            guard_reason: "workspace is currently locked",
            schema: json!({
                "type": "object",
                "required": ["note"],
                "properties": {
                    "note": { "type": "string" }
                }
            }),
        },
        SetWorkspaceLock {
            tool: "workspace.set_lock",
            label: "Toggle Workspace Lock",
            description: "Lock or unlock workspace mutations.",
            side_effect: SideEffectLevel::Reversible,
            guard: true,
            guard_reason: "always allowed",
            schema: json!({
                "type": "object",
                "required": ["locked"],
                "properties": {
                    "locked": { "type": "boolean" }
                }
            }),
        },
        PublishRelease {
            tool: "workspace.publish_release",
            label: "Publish Release (Irreversible)",
            description: "Publish release to external endpoint. Freezes ShadowBranch and triggers Human Approval Gate.",
            side_effect: SideEffectLevel::Irreversible,
            guard: computed.can_publish_release,
            guard_reason: "cannot publish: workspace must be unlocked, release_note non-empty, and at least 1 task completed with 0 high-priority open tasks",
            schema: json!({
                "type": "object",
                "required": ["version", "target_endpoint"],
                "properties": {
                    "version": { "type": "string" },
                    "target_endpoint": { "type": "string" }
                }
            }),
        },
    }
}

/// 状態のシリアライズ形式がすべてを含むので、スナップショットに添えるデータはない（ADR-0051）。
impl penumbra_core::replication::ReplicaBulk for WorkspaceDomain {}

impl StateDomain for WorkspaceDomain {
    type State = WorkspaceState;
    type Computed = WorkspaceComputed;
    type Action = WorkspaceAction;
    type Effect = WorkspaceEffect;
    type EffectResult = WorkspaceEffectResult;

    fn domain_name() -> &'static str {
        "workspace"
    }

    fn initial_state() -> Self::State {
        let mut tasks = imbl::OrdMap::new();
        tasks.insert(
            "T-1".to_string(),
            TaskItem {
                id: "T-1".to_string(),
                title: "Verify capability signatures".to_string(),
                completed: true,
                priority: 5,
            },
        );
        WorkspaceState {
            workspace_locked: false,
            release_note: String::new(),
            tasks,
            published_releases: imbl::Vector::new(),
        }
    }

    fn compute(state: &Self::State) -> Self::Computed {
        // Rayon による DAG 階層並列計算
        let ((total_tasks, completed_tasks), high_priority_open) = parallel_compute_2(
            || {
                let total = state.tasks.len();
                let done = state.tasks.values().filter(|t| t.completed).count();
                (total, done)
            },
            || {
                state
                    .tasks
                    .values()
                    .filter(|t| !t.completed && t.priority >= 4)
                    .count()
            },
        );

        let remaining_tasks = total_tasks.saturating_sub(completed_tasks);
        let can_edit = !state.workspace_locked;
        let can_publish_release = can_edit
            && !state.release_note.trim().is_empty()
            && completed_tasks > 0
            && high_priority_open == 0;

        WorkspaceComputed {
            total_tasks,
            completed_tasks,
            remaining_tasks,
            high_priority_open,
            can_edit,
            can_publish_release,
        }
    }

    fn action_meta(action: &Self::Action) -> ActionMeta {
        match action {
            WorkspaceAction::InspectSummary {} => ActionMeta {
                name: "workspace.inspect_summary".to_string(),
                resource: "/workspace/summary".to_string(),
                side_effect: SideEffectLevel::ReadOnly,
                cost: 0,
                risk_score: 0,
                summary: "Inspect workspace summary".to_string(),
                external_destination: None,
                monetary_amount: None,
            },
            WorkspaceAction::AddTask { id, title, .. } => ActionMeta {
                name: "workspace.add_task".to_string(),
                resource: format!("/workspace/tasks/{id}"),
                side_effect: SideEffectLevel::Reversible,
                cost: 1,
                risk_score: 15,
                summary: format!("Add task {id}: {title}"),
                external_destination: None,
                monetary_amount: None,
            },
            WorkspaceAction::ToggleTask { id, completed } => ActionMeta {
                name: "workspace.toggle_task".to_string(),
                resource: format!("/workspace/tasks/{id}"),
                side_effect: SideEffectLevel::Reversible,
                cost: 1,
                risk_score: 10,
                summary: format!("Set task {id} completed={completed}"),
                external_destination: None,
                monetary_amount: None,
            },
            WorkspaceAction::SetReleaseNote { .. } => ActionMeta {
                name: "workspace.set_release_note".to_string(),
                resource: "/workspace/release_note".to_string(),
                side_effect: SideEffectLevel::Reversible,
                cost: 1,
                risk_score: 15,
                summary: "Update release note draft".to_string(),
                external_destination: None,
                monetary_amount: None,
            },
            WorkspaceAction::SetWorkspaceLock { locked } => ActionMeta {
                name: "workspace.set_lock".to_string(),
                resource: "/workspace/lock".to_string(),
                side_effect: SideEffectLevel::Reversible,
                cost: 1,
                risk_score: 30,
                summary: format!("Set workspace_locked={locked}"),
                external_destination: None,
                monetary_amount: None,
            },
            WorkspaceAction::PublishRelease {
                version,
                target_endpoint,
            } => ActionMeta {
                name: "workspace.publish_release".to_string(),
                resource: format!("/workspace/releases/{version}"),
                side_effect: SideEffectLevel::Irreversible,
                cost: 5,
                risk_score: 85,
                summary: format!("Publish release {version} to {target_endpoint}"),
                external_destination: Some(target_endpoint.clone()),
                monetary_amount: None,
            },
        }
    }

    fn check_guard(
        state: &Self::State,
        computed: &Self::Computed,
        action: &Self::Action,
    ) -> Result<(), String> {
        // まずマクロ生成の共通ガードを評価
        dual_generated::check_guard(state, computed, action)?;
        // 追加の引数整合性ガード
        if let WorkspaceAction::ToggleTask { id, .. } = action {
            if !state.tasks.contains_key(id) {
                return Err(format!("task '{id}' does not exist"));
            }
        }
        Ok(())
    }

    fn transition(state: &Self::State, action: &Self::Action) -> TransitionOutput<Self> {
        match action {
            WorkspaceAction::InspectSummary {} => {
                let comp = Self::compute(state);
                TransitionOutput {
                    new_state: state.clone(),
                    pending_effect: None,
                    read_result: Some(json!({
                        "workspace_locked": state.workspace_locked,
                        "release_note": state.release_note,
                        "computed": comp,
                    })),
                }
            }
            WorkspaceAction::AddTask {
                id,
                title,
                priority,
            } => {
                let mut next = state.clone();
                next.tasks.insert(
                    id.clone(),
                    TaskItem {
                        id: id.clone(),
                        title: title.clone(),
                        completed: false,
                        priority: (*priority).clamp(1, 5),
                    },
                );
                TransitionOutput {
                    new_state: next,
                    pending_effect: None,
                    read_result: None,
                }
            }
            WorkspaceAction::ToggleTask { id, completed } => {
                let mut next = state.clone();
                if let Some(mut task) = next.tasks.get(id).cloned() {
                    task.completed = *completed;
                    next.tasks.insert(id.clone(), task);
                }
                TransitionOutput {
                    new_state: next,
                    pending_effect: None,
                    read_result: None,
                }
            }
            WorkspaceAction::SetReleaseNote { note } => {
                let mut next = state.clone();
                next.release_note.clone_from(note);
                TransitionOutput {
                    new_state: next,
                    pending_effect: None,
                    read_result: None,
                }
            }
            WorkspaceAction::SetWorkspaceLock { locked } => {
                let mut next = state.clone();
                next.workspace_locked = *locked;
                TransitionOutput {
                    new_state: next,
                    pending_effect: None,
                    read_result: None,
                }
            }
            WorkspaceAction::PublishRelease {
                version,
                target_endpoint,
            } => {
                let completed_tasks = state.tasks.values().filter(|t| t.completed).count();
                let effect = WorkspaceEffect::DeployRelease {
                    version: version.clone(),
                    note: state.release_note.clone(),
                    completed_tasks,
                    target_endpoint: target_endpoint.clone(),
                    simulated_delay_ms: 25,
                };
                TransitionOutput {
                    new_state: state.clone(),
                    pending_effect: Some(effect),
                    read_result: None,
                }
            }
        }
    }

    fn apply_effect_result(state: &Self::State, result: Self::EffectResult) -> Self::State {
        let mut next = state.clone();
        match result {
            WorkspaceEffectResult::ReleasePublished(rel) => {
                next.published_releases.push_back(rel);
            }
        }
        next
    }

    fn diff_states(base: &Self::State, draft: &Self::State) -> StateDiff {
        let mut entries = Vec::new();
        if base.workspace_locked != draft.workspace_locked {
            entries.push(DiffEntry {
                path: "/workspace/lock".to_string(),
                kind: DiffKind::Modified,
                before: Some(base.workspace_locked.to_string()),
                after: Some(draft.workspace_locked.to_string()),
            });
        }
        if base.release_note != draft.release_note {
            entries.push(DiffEntry {
                path: "/workspace/release_note".to_string(),
                kind: DiffKind::Modified,
                before: Some(base.release_note.clone()),
                after: Some(draft.release_note.clone()),
            });
        }
        for (id, draft_task) in &draft.tasks {
            match base.tasks.get(id) {
                None => entries.push(DiffEntry {
                    path: format!("/workspace/tasks/{id}"),
                    kind: DiffKind::Added,
                    before: None,
                    after: Some(format!(
                        "{} (done={}, p={})",
                        draft_task.title, draft_task.completed, draft_task.priority
                    )),
                }),
                Some(base_task) if base_task != draft_task => entries.push(DiffEntry {
                    path: format!("/workspace/tasks/{id}"),
                    kind: DiffKind::Modified,
                    before: Some(format!(
                        "{} (done={}, p={})",
                        base_task.title, base_task.completed, base_task.priority
                    )),
                    after: Some(format!(
                        "{} (done={}, p={})",
                        draft_task.title, draft_task.completed, draft_task.priority
                    )),
                }),
                _ => {}
            }
        }
        for (id, base_task) in &base.tasks {
            if !draft.tasks.contains_key(id) {
                entries.push(DiffEntry {
                    path: format!("/workspace/tasks/{id}"),
                    kind: DiffKind::Removed,
                    before: Some(base_task.title.clone()),
                    after: None,
                });
            }
        }
        StateDiff { entries }
    }

    fn project_mcp_tools(state: &Self::State, computed: &Self::Computed) -> Vec<McpToolSpec> {
        dual_generated::project_mcp_tools(state, computed)
    }

    fn project_view(
        main: &Self::State,
        main_computed: &Self::Computed,
        shadow: Option<(&Self::State, &Self::Computed)>,
        awaiting_approval: bool,
    ) -> ViewNodeIr {
        let mut children = Vec::new();

        // Layer 0: 確定状態（Main UI）のアクションボタン（MCPと同一guard式から生成）
        let main_buttons = dual_generated::project_action_buttons(main, main_computed, 0);
        children.push(ViewNodeIr {
            id: "panel:main_actions".to_string(),
            kind: "ActionBar".to_string(),
            label: format!(
                "Main UI (tasks: {}/{})",
                main_computed.completed_tasks, main_computed.total_tasks
            ),
            enabled: true,
            layer_tag: 0,
            diff_badge: None,
            children: main_buttons,
        });

        // Layer 1: AI プレビュー差分（Shadow Diff ハイライト）
        if let Some((draft, draft_computed)) = shadow {
            let diff = Self::diff_states(main, draft);
            let shadow_buttons = dual_generated::project_action_buttons(draft, draft_computed, 1);
            children.push(ViewNodeIr {
                id: "overlay:shadow_diff".to_string(),
                kind: "ShadowOverlay".to_string(),
                label: format!("AI Shadow Preview ({} changes)", diff.entries.len()),
                enabled: true,
                layer_tag: 1,
                diff_badge: Some(format!("+{} diffs", diff.entries.len())),
                children: shadow_buttons,
            });
        }

        // Layer 2: カーネル管理下セキュア枠（Secure Chrome）を必ず配列の最後尾へ強制挿入
        if awaiting_approval {
            children.push(ViewNodeIr {
                id: "kernel:secure_chrome".to_string(),
                kind: "SecureChromeApprovalGate".to_string(),
                label: "KERNEL SECURE CHROME: Irreversible Action Awaiting Human Approval"
                    .to_string(),
                enabled: true,
                layer_tag: 2,
                diff_badge: Some("APPROVAL REQUIRED".to_string()),
                children: vec![
                    ViewNodeIr {
                        id: "kernel:btn_approve".to_string(),
                        kind: "KernelButton".to_string(),
                        label: "Approve & Commit".to_string(),
                        enabled: true,
                        layer_tag: 2,
                        diff_badge: None,
                        children: Vec::new(),
                    },
                    ViewNodeIr {
                        id: "kernel:btn_reject".to_string(),
                        kind: "KernelButton".to_string(),
                        label: "Reject & Rollback".to_string(),
                        enabled: true,
                        layer_tag: 2,
                        diff_badge: None,
                        children: Vec::new(),
                    },
                ],
            });
        }

        ViewNodeIr {
            id: "root:workspace".to_string(),
            kind: "RootWindow".to_string(),
            label: "Penumbra Workspace".to_string(),
            enabled: true,
            layer_tag: 0,
            diff_badge: None,
            children,
        }
    }

    fn parse_mcp_call(tool_name: &str, args: serde_json::Value) -> Result<Self::Action, String> {
        match tool_name {
            "workspace.inspect_summary" => Ok(WorkspaceAction::InspectSummary {}),
            "workspace.add_task" => {
                let id = args
                    .get("id")
                    .and_then(|v| v.as_str())
                    .ok_or("missing string field 'id'")?
                    .to_string();
                let title = args
                    .get("title")
                    .and_then(|v| v.as_str())
                    .ok_or("missing string field 'title'")?
                    .to_string();
                let priority = args
                    .get("priority")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(3) as u8;
                Ok(WorkspaceAction::AddTask {
                    id,
                    title,
                    priority,
                })
            }
            "workspace.toggle_task" => {
                let id = args
                    .get("id")
                    .and_then(|v| v.as_str())
                    .ok_or("missing string field 'id'")?
                    .to_string();
                let completed = args
                    .get("completed")
                    .and_then(serde_json::Value::as_bool)
                    .ok_or("missing bool field 'completed'")?;
                Ok(WorkspaceAction::ToggleTask { id, completed })
            }
            "workspace.set_release_note" => {
                let note = args
                    .get("note")
                    .and_then(|v| v.as_str())
                    .ok_or("missing string field 'note'")?
                    .to_string();
                Ok(WorkspaceAction::SetReleaseNote { note })
            }
            "workspace.set_lock" => {
                let locked = args
                    .get("locked")
                    .and_then(serde_json::Value::as_bool)
                    .ok_or("missing bool field 'locked'")?;
                Ok(WorkspaceAction::SetWorkspaceLock { locked })
            }
            "workspace.publish_release" => {
                let version = args
                    .get("version")
                    .and_then(|v| v.as_str())
                    .ok_or("missing string field 'version'")?
                    .to_string();
                let target_endpoint = args
                    .get("target_endpoint")
                    .and_then(|v| v.as_str())
                    .ok_or("missing string field 'target_endpoint'")?
                    .to_string();
                Ok(WorkspaceAction::PublishRelease {
                    version,
                    target_endpoint,
                })
            }
            other => Err(format!("unknown workspace tool '{other}'")),
        }
    }
}

impl EffectExecutor for WorkspaceDomain {
    type Context = ();

    fn execute_effect(
        _ctx: std::sync::Arc<()>,
        effect: Self::Effect,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<Self::EffectResult, String>> + Send>> {
        Box::pin(async move {
            match effect {
                WorkspaceEffect::DeployRelease {
                    version,
                    note,
                    completed_tasks,
                    target_endpoint: _,
                    simulated_delay_ms,
                } => {
                    tokio::select! {
                        () = cancel.cancelled() => {
                            Err(format!("deploy release {version} cancelled"))
                        }
                        () = tokio::time::sleep(Duration::from_millis(simulated_delay_ms)) => {
                            Ok(WorkspaceEffectResult::ReleasePublished(PublishedRelease {
                                version,
                                note,
                                completed_tasks,
                            }))
                        }
                    }
                }
            }
        })
    }
}
