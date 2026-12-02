//! 異種 `OsCoreStore` ドメイン間の Saga 補償トランザクション統合テスト（ADR-0076）。

use penumbra_capability::attestation::{ApprovalSigner, DeviceRegistry};
use penumbra_capability::env::Environment;
use penumbra_capability::{CapabilityAuthority, CapabilityManifest, SideEffectLevel};
use penumbra_core::core_types::{
    ActionMeta, DiffEntry, DiffKind, McpToolSpec, StateDiff, StateDomain, TransitionOutput,
    ViewNodeIr,
};
use penumbra_core::saga::{SagaError, SagaStatus, SagaStepSpec, SagaStepState};
use penumbra_hal::signer::SoftwareSigner;
use penumbra_store::{EffectExecutor, OsCoreStore, SagaCoordinator, StoreConfig, StoreHandle};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// 逆順補償の実行順序をドメイン横断で検証するための共有トレースログ。
#[derive(Debug, Default, Clone)]
struct CompensationLog(Arc<Mutex<Vec<String>>>);

impl CompensationLog {
    fn push(&self, entry: impl Into<String>) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(entry.into());
    }

    fn entries(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

// ── Domain 1: LedgerDomain（残高引当・解放） ──────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct LedgerState {
    reserved_cents: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum LedgerAction {
    Reserve { cents: i64 },
    Release { cents: i64 },
    Inspect {},
}

#[derive(Debug)]
struct LedgerDomain;

#[derive(Default)]
struct LedgerCtx(CompensationLog);

impl StateDomain for LedgerDomain {
    type State = LedgerState;
    type Computed = i64;
    type Action = LedgerAction;
    type Effect = String;
    type EffectResult = ();

    fn domain_name() -> &'static str {
        "ledger"
    }

    fn initial_state() -> Self::State {
        LedgerState { reserved_cents: 0 }
    }

    fn compute(state: &Self::State) -> Self::Computed {
        state.reserved_cents
    }

    fn action_meta(action: &Self::Action) -> ActionMeta {
        match action {
            LedgerAction::Reserve { cents } => ActionMeta {
                name: "ledger.reserve".to_string(),
                resource: "/ledger/funds".to_string(),
                side_effect: SideEffectLevel::Reversible,
                cost: 1,
                risk_score: 10,
                summary: format!("reserve {cents}"),
                external_destination: None,
                monetary_amount: None,
            },
            LedgerAction::Release { cents } => ActionMeta {
                name: "ledger.release".to_string(),
                resource: "/ledger/funds".to_string(),
                side_effect: SideEffectLevel::Reversible,
                cost: 1,
                risk_score: 5,
                summary: format!("release {cents}"),
                external_destination: None,
                monetary_amount: None,
            },
            LedgerAction::Inspect {} => ActionMeta {
                name: "ledger.inspect".to_string(),
                resource: "/ledger/funds".to_string(),
                side_effect: SideEffectLevel::ReadOnly,
                cost: 0,
                risk_score: 0,
                summary: "inspect".to_string(),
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
            LedgerAction::Reserve { cents } if *cents <= 0 => {
                Err("cents must be positive".to_string())
            }
            LedgerAction::Release { cents } if state.reserved_cents < *cents => {
                Err("insufficient reserved funds to release".to_string())
            }
            _ => Ok(()),
        }
    }

    fn transition(state: &Self::State, action: &Self::Action) -> TransitionOutput<Self> {
        match action {
            LedgerAction::Reserve { cents } => TransitionOutput {
                new_state: LedgerState {
                    reserved_cents: state.reserved_cents + cents,
                },
                pending_effect: None,
                read_result: None,
            },
            LedgerAction::Release { cents } => TransitionOutput {
                new_state: LedgerState {
                    reserved_cents: state.reserved_cents - cents,
                },
                pending_effect: Some(format!("ledger.release:{cents}")),
                read_result: None,
            },
            LedgerAction::Inspect {} => TransitionOutput {
                new_state: state.clone(),
                pending_effect: None,
                read_result: Some(json!({ "reserved_cents": state.reserved_cents })),
            },
        }
    }

    fn apply_effect_result(state: &Self::State, (): Self::EffectResult) -> Self::State {
        state.clone()
    }

    fn diff_states(base: &Self::State, draft: &Self::State) -> StateDiff {
        if base == draft {
            StateDiff::default()
        } else {
            StateDiff {
                entries: vec![DiffEntry {
                    path: "/ledger/reserved_cents".to_string(),
                    kind: DiffKind::Modified,
                    before: Some(base.reserved_cents.to_string()),
                    after: Some(draft.reserved_cents.to_string()),
                }],
            }
        }
    }

    fn project_mcp_tools(_state: &Self::State, _computed: &Self::Computed) -> Vec<McpToolSpec> {
        Vec::new()
    }

    fn project_view(
        _main: &Self::State,
        _main_computed: &Self::Computed,
        _shadow: Option<(&Self::State, &Self::Computed)>,
        _awaiting_approval: bool,
    ) -> ViewNodeIr {
        ViewNodeIr {
            id: "root:ledger".to_string(),
            kind: "Root".to_string(),
            label: "Ledger".to_string(),
            enabled: true,
            layer_tag: 0,
            diff_badge: None,
            children: Vec::new(),
        }
    }

    fn parse_mcp_call(tool_name: &str, args: Value) -> Result<Self::Action, String> {
        let op = match tool_name {
            "ledger.reserve" => "reserve",
            "ledger.release" => "release",
            "ledger.inspect" => "inspect",
            other => return Err(format!("unknown ledger tool '{other}'")),
        };
        let mut map = args.as_object().cloned().unwrap_or_default();
        map.insert("op".to_string(), json!(op));
        serde_json::from_value(Value::Object(map)).map_err(|e| e.to_string())
    }
}

impl EffectExecutor for LedgerDomain {
    type Context = LedgerCtx;

    fn execute_effect(
        ctx: Arc<Self::Context>,
        effect: Self::Effect,
        _cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<Self::EffectResult, String>> + Send>> {
        Box::pin(async move {
            ctx.0.push(effect);
            Ok(())
        })
    }
}

// ── Domain 2: InventoryDomain（在庫確保・復元） ───────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct InventoryState {
    available_units: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum InventoryAction {
    Allocate { units: i64 },
    Restock { units: i64 },
}

#[derive(Debug)]
struct InventoryDomain;

#[derive(Default)]
struct InventoryCtx(CompensationLog);

impl StateDomain for InventoryDomain {
    type State = InventoryState;
    type Computed = i64;
    type Action = InventoryAction;
    type Effect = String;
    type EffectResult = ();

    fn domain_name() -> &'static str {
        "inventory"
    }

    fn initial_state() -> Self::State {
        InventoryState {
            available_units: 10,
        }
    }

    fn compute(state: &Self::State) -> Self::Computed {
        state.available_units
    }

    fn action_meta(action: &Self::Action) -> ActionMeta {
        match action {
            InventoryAction::Allocate { units } => ActionMeta {
                name: "inventory.allocate".to_string(),
                resource: "/inventory/stock".to_string(),
                side_effect: SideEffectLevel::Reversible,
                cost: 1,
                risk_score: 10,
                summary: format!("allocate {units}"),
                external_destination: None,
                monetary_amount: None,
            },
            InventoryAction::Restock { units } => ActionMeta {
                name: "inventory.restock".to_string(),
                resource: "/inventory/stock".to_string(),
                side_effect: SideEffectLevel::Reversible,
                cost: 1,
                risk_score: 5,
                summary: format!("restock {units}"),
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
            InventoryAction::Allocate { units } if state.available_units < *units => {
                Err("not enough stock".to_string())
            }
            _ => Ok(()),
        }
    }

    fn transition(state: &Self::State, action: &Self::Action) -> TransitionOutput<Self> {
        match action {
            InventoryAction::Allocate { units } => TransitionOutput {
                new_state: InventoryState {
                    available_units: state.available_units - units,
                },
                pending_effect: None,
                read_result: None,
            },
            InventoryAction::Restock { units } => TransitionOutput {
                new_state: InventoryState {
                    available_units: state.available_units + units,
                },
                pending_effect: Some(format!("inventory.restock:{units}")),
                read_result: None,
            },
        }
    }

    fn apply_effect_result(state: &Self::State, (): Self::EffectResult) -> Self::State {
        state.clone()
    }

    fn diff_states(_base: &Self::State, _draft: &Self::State) -> StateDiff {
        StateDiff::default()
    }

    fn project_mcp_tools(_state: &Self::State, _computed: &Self::Computed) -> Vec<McpToolSpec> {
        Vec::new()
    }

    fn project_view(
        _main: &Self::State,
        _main_computed: &Self::Computed,
        _shadow: Option<(&Self::State, &Self::Computed)>,
        _awaiting_approval: bool,
    ) -> ViewNodeIr {
        ViewNodeIr {
            id: "root:inv".to_string(),
            kind: "Root".to_string(),
            label: "Inv".to_string(),
            enabled: true,
            layer_tag: 0,
            diff_badge: None,
            children: Vec::new(),
        }
    }

    fn parse_mcp_call(tool_name: &str, args: Value) -> Result<Self::Action, String> {
        let op = match tool_name {
            "inventory.allocate" => "allocate",
            "inventory.restock" => "restock",
            other => return Err(format!("unknown inventory tool '{other}'")),
        };
        let mut map = args.as_object().cloned().unwrap_or_default();
        map.insert("op".to_string(), json!(op));
        serde_json::from_value(Value::Object(map)).map_err(|e| e.to_string())
    }
}

impl EffectExecutor for InventoryDomain {
    type Context = InventoryCtx;

    fn execute_effect(
        ctx: Arc<Self::Context>,
        effect: Self::Effect,
        _cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<Self::EffectResult, String>> + Send>> {
        Box::pin(async move {
            ctx.0.push(effect);
            Ok(())
        })
    }
}

// ── Domain 3: DeployDomain（Irreversible 外部デプロイ・Effect 失敗再現対応） ────

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct DeployState {
    active_release: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum DeployAction {
    Ship { version: String, fail_effect: bool },
    Rollback {},
}

#[derive(Debug)]
struct DeployDomain;

#[derive(Default)]
struct DeployCtx(CompensationLog);

impl StateDomain for DeployDomain {
    type State = DeployState;
    type Computed = bool;
    type Action = DeployAction;
    type Effect = (String, bool);
    type EffectResult = ();

    fn domain_name() -> &'static str {
        "deploy"
    }

    fn initial_state() -> Self::State {
        DeployState {
            active_release: None,
        }
    }

    fn compute(state: &Self::State) -> Self::Computed {
        state.active_release.is_some()
    }

    fn action_meta(action: &Self::Action) -> ActionMeta {
        match action {
            DeployAction::Ship { version, .. } => ActionMeta {
                name: "deploy.ship".to_string(),
                resource: "/deploy/prod".to_string(),
                side_effect: SideEffectLevel::Irreversible,
                cost: 3,
                risk_score: 75,
                summary: format!("ship {version}"),
                external_destination: None,
                monetary_amount: None,
            },
            DeployAction::Rollback {} => ActionMeta {
                name: "deploy.rollback".to_string(),
                resource: "/deploy/prod".to_string(),
                side_effect: SideEffectLevel::Irreversible,
                cost: 2,
                risk_score: 30,
                summary: "rollback external release".to_string(),
                external_destination: None,
                monetary_amount: None,
            },
        }
    }

    fn check_guard(
        _state: &Self::State,
        _computed: &Self::Computed,
        _action: &Self::Action,
    ) -> Result<(), String> {
        Ok(())
    }

    fn transition(_state: &Self::State, action: &Self::Action) -> TransitionOutput<Self> {
        match action {
            DeployAction::Ship {
                version,
                fail_effect,
            } => TransitionOutput {
                new_state: DeployState {
                    active_release: Some(version.clone()),
                },
                pending_effect: Some((version.clone(), *fail_effect)),
                read_result: None,
            },
            DeployAction::Rollback {} => TransitionOutput {
                new_state: DeployState {
                    active_release: None,
                },
                pending_effect: Some(("deploy.rollback".to_string(), false)),
                read_result: None,
            },
        }
    }

    fn apply_effect_result(state: &Self::State, (): Self::EffectResult) -> Self::State {
        state.clone()
    }

    fn diff_states(_base: &Self::State, _draft: &Self::State) -> StateDiff {
        StateDiff::default()
    }

    fn project_mcp_tools(_state: &Self::State, _computed: &Self::Computed) -> Vec<McpToolSpec> {
        Vec::new()
    }

    fn project_view(
        _main: &Self::State,
        _main_computed: &Self::Computed,
        _shadow: Option<(&Self::State, &Self::Computed)>,
        _awaiting_approval: bool,
    ) -> ViewNodeIr {
        ViewNodeIr {
            id: "root:deploy".to_string(),
            kind: "Root".to_string(),
            label: "Deploy".to_string(),
            enabled: true,
            layer_tag: 0,
            diff_badge: None,
            children: Vec::new(),
        }
    }

    fn parse_mcp_call(tool_name: &str, args: Value) -> Result<Self::Action, String> {
        let op = match tool_name {
            "deploy.ship" => "ship",
            "deploy.rollback" => "rollback",
            other => return Err(format!("unknown deploy tool '{other}'")),
        };
        let mut map = args.as_object().cloned().unwrap_or_default();
        map.insert("op".to_string(), json!(op));
        serde_json::from_value(Value::Object(map)).map_err(|e| e.to_string())
    }
}

impl EffectExecutor for DeployDomain {
    type Context = DeployCtx;

    fn execute_effect(
        ctx: Arc<Self::Context>,
        effect: Self::Effect,
        _cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<Self::EffectResult, String>> + Send>> {
        Box::pin(async move {
            let (tag, should_fail) = effect;
            if should_fail {
                Err(format!("remote deploy endpoint rejected '{tag}'"))
            } else {
                ctx.0.push(tag);
                Ok(())
            }
        })
    }
}

struct SagaHarness {
    auth: Arc<CapabilityAuthority>,
    signer: SoftwareSigner,
    ledger: StoreHandle<LedgerDomain>,
    inventory: StoreHandle<InventoryDomain>,
    deploy: StoreHandle<DeployDomain>,
    coordinator: SagaCoordinator,
    comp_log: CompensationLog,
    handles: Vec<JoinHandle<()>>,
}

impl SagaHarness {
    fn boot() -> Self {
        let (env, _clock) = Environment::deterministic(2026, 1_700_000_000_000);
        let signer = SoftwareSigner::generate().expect("generate software signer");
        let mut approval_devices = DeviceRegistry::new();
        approval_devices
            .register_signer("alice", &signer)
            .expect("register signer");

        let auth = Arc::new(CapabilityAuthority::new(
            "kernel",
            [0x33u8; 32],
            env.clone(),
        ));
        let cfg = StoreConfig {
            approval_devices,
            ..StoreConfig::default()
        };

        let comp_log = CompensationLog::default();
        let (ledger, h1) = OsCoreStore::<LedgerDomain>::spawn_with_context(
            auth.clone(),
            1,
            32,
            cfg.clone(),
            LedgerCtx(comp_log.clone()),
        );
        let (inventory, h2) = OsCoreStore::<InventoryDomain>::spawn_with_context(
            auth.clone(),
            2,
            32,
            cfg.clone(),
            InventoryCtx(comp_log.clone()),
        );
        let (deploy, h3) = OsCoreStore::<DeployDomain>::spawn_with_context(
            auth.clone(),
            3,
            32,
            cfg,
            DeployCtx(comp_log.clone()),
        );

        let coordinator = SagaCoordinator::new(env)
            .with_store(ledger.clone())
            .with_store(inventory.clone())
            .with_store(deploy.clone());

        Self {
            auth,
            signer,
            ledger,
            inventory,
            deploy,
            coordinator,
            comp_log,
            handles: vec![h1, h2, h3],
        }
    }

    fn full_token(&self) -> penumbra_capability::CapabilityToken {
        self.auth.approve_manifest(&CapabilityManifest {
            task_name: "cross-domain-release".to_string(),
            justification: "coordinate ledger, inventory, and deploy".to_string(),
            requested_subject: "saga-agent".to_string(),
            requested_actions: ["*"].into_iter().map(String::from).collect(),
            resource_prefix: "/".to_string(),
            max_side_effect: SideEffectLevel::Irreversible,
            ttl_ms: 60_000,
            max_effect_budget: 50,
        })
    }

    async fn shutdown(self) {
        self.ledger.shutdown().await;
        self.inventory.shutdown().await;
        self.deploy.shutdown().await;
        for h in self.handles {
            let _ = h.await;
        }
    }
}

fn three_domain_steps(fail_deploy_effect: bool, pin_deploy_rev: bool) -> Vec<SagaStepSpec> {
    vec![
        SagaStepSpec {
            domain: "ledger".to_string(),
            forward_tool: "ledger.reserve".to_string(),
            forward_args: json!({ "cents": 500 }),
            compensation_tool: "ledger.release".to_string(),
            compensation_args: json!({ "cents": 500 }),
            pin_base_revision: false,
        },
        SagaStepSpec {
            domain: "inventory".to_string(),
            forward_tool: "inventory.allocate".to_string(),
            forward_args: json!({ "units": 3 }),
            compensation_tool: "inventory.restock".to_string(),
            compensation_args: json!({ "units": 3 }),
            pin_base_revision: false,
        },
        SagaStepSpec {
            domain: "deploy".to_string(),
            forward_tool: "deploy.ship".to_string(),
            forward_args: json!({ "version": "v1.2.0", "fail_effect": fail_deploy_effect }),
            compensation_tool: "deploy.rollback".to_string(),
            compensation_args: json!({}),
            pin_base_revision: pin_deploy_rev,
        },
    ]
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn saga_happy_path_stages_awaits_attested_approval_and_commits_all_domains() {
    let h = SagaHarness::boot();
    let token = h.full_token();

    let staged = h
        .coordinator
        .stage_saga("saga-agent", token, three_domain_steps(false, false))
        .await
        .expect("stage saga");
    assert_eq!(staged.status, SagaStatus::AwaitingApproval);

    // Phase 1 完了時点では全ドメインの Main は一切変わっていない
    assert_eq!(h.ledger.snapshot().main_state.reserved_cents, 0);
    assert_eq!(h.inventory.snapshot().main_state.available_units, 10);
    assert_eq!(h.deploy.snapshot().main_state.active_release, None);

    // 署名付きで承認コミット -> 全ドメインが順番にコミット＆Effect 完了
    let committed = h
        .coordinator
        .commit_saga(
            staged.saga_id,
            "alice",
            Some(&h.signer as &dyn ApprovalSigner),
        )
        .await
        .expect("commit saga");
    assert_eq!(committed.status, SagaStatus::Completed);
    assert_eq!(h.ledger.snapshot().main_state.reserved_cents, 500);
    assert_eq!(h.inventory.snapshot().main_state.available_units, 7);
    assert_eq!(
        h.deploy.snapshot().main_state.active_release.as_deref(),
        Some("v1.2.0")
    );

    h.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn saga_phase1_failure_discards_earlier_shadow_branches_with_zero_main_writes() {
    let h = SagaHarness::boot();
    let token = h.full_token();

    // Step 1 (inventory) が在庫上限 10 を超える 99 個を要求 -> Phase 1 で guard 失敗
    let mut steps = three_domain_steps(false, false);
    steps[1].forward_args = json!({ "units": 99 });

    let record = h
        .coordinator
        .stage_saga("saga-agent", token, steps)
        .await
        .expect("stage returns aborted record");
    assert!(matches!(record.status, SagaStatus::AbortedCleanly { .. }));
    assert_eq!(record.step_states[0], SagaStepState::RolledBackShadow);
    assert!(matches!(
        record.step_states[1],
        SagaStepState::Failed { .. }
    ));
    assert_eq!(record.step_states[2], SagaStepState::Pending);

    // Step 0 (ledger) の ShadowBranch も綺麗に破棄され、Main リビジョン 0 のまま無傷
    assert!(h.ledger.snapshot().shadow_branches.is_empty());
    assert_eq!(h.ledger.snapshot().revision.0, 0);
    assert_eq!(h.comp_log.entries(), Vec::<String>::new());

    h.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn saga_phase2_async_effect_failure_compensates_all_committed_domains_in_reverse_order() {
    let h = SagaHarness::boot();
    let token = h.full_token();

    // Step 2 (deploy.ship) が承認コミット後に非同期 Effect で失敗するケース
    let staged = h
        .coordinator
        .stage_saga("saga-agent", token, three_domain_steps(true, false))
        .await
        .expect("stage saga");

    let aborted = h
        .coordinator
        .commit_saga(
            staged.saga_id,
            "alice",
            Some(&h.signer as &dyn ApprovalSigner),
        )
        .await
        .expect("commit handles failure via compensation");

    assert!(matches!(
        aborted.status,
        SagaStatus::AbortedAndCompensated { failed_step: 2, .. }
    ));

    // 全 3 ドメインの状態が補償アクションによって完全に初期値へ巻き戻っていること！
    assert_eq!(h.ledger.snapshot().main_state.reserved_cents, 0);
    assert_eq!(h.inventory.snapshot().main_state.available_units, 10);
    assert_eq!(h.deploy.snapshot().main_state.active_release, None);

    // 補償の実行順序が厳密に逆順（deploy -> inventory -> ledger）であり、
    // Irreversible な外部補償 Effect ("deploy.rollback") も署名検証を通過して実行されたこと！
    assert_eq!(
        aborted.compensated_domains,
        vec![
            "deploy".to_string(),
            "inventory".to_string(),
            "ledger".to_string(),
        ]
    );
    assert_eq!(h.comp_log.entries(), vec!["deploy.rollback".to_string()]);

    h.shutdown().await;
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime")]
async fn saga_phase2_pre_commit_rejection_compensates_only_prior_steps_and_preflight_checks_token()
{
    let h = SagaHarness::boot();
    let token = h.full_token();

    // 1. 署名なしで Irreversible な Step 2 をコミットしようとすると、Step 0, 1 コミット後に
    //    Step 2 が AttestationRequired で Main コミット前に拒否される -> Step 1, 0 のみ逆順補償！
    let staged = h
        .coordinator
        .stage_saga(
            "saga-agent",
            token.clone(),
            three_domain_steps(false, false),
        )
        .await
        .expect("stage saga");

    let aborted = h
        .coordinator
        .commit_saga(staged.saga_id, "alice", None)
        .await
        .expect("commit unwinds");
    assert!(matches!(
        aborted.status,
        SagaStatus::AbortedAndCompensated { failed_step: 2, .. }
    ));
    assert_eq!(h.ledger.snapshot().main_state.reserved_cents, 0);
    assert_eq!(h.inventory.snapshot().main_state.available_units, 10);
    assert_eq!(h.deploy.snapshot().main_state.active_release, None);
    // Step 2 の ShadowBranch も残留せず破棄されている
    assert!(h.deploy.snapshot().shadow_branches.is_empty());
    assert_eq!(
        aborted.compensated_domains,
        vec!["inventory".to_string(), "ledger".to_string()]
    );

    // 2. 補償アクションの権限を持たないトークンは Preflight 段階で即拒否され、1 つもステージングされない
    let no_comp_token = h.auth.approve_manifest(&CapabilityManifest {
        task_name: "missing-comp".to_string(),
        justification: "only forward tools".to_string(),
        requested_subject: "saga-agent".to_string(),
        requested_actions: ["ledger.reserve", "inventory.allocate", "deploy.ship"]
            .into_iter()
            .map(String::from)
            .collect(),
        resource_prefix: "/".to_string(),
        max_side_effect: SideEffectLevel::Irreversible,
        ttl_ms: 60_000,
        max_effect_budget: 20,
    });
    let err = h
        .coordinator
        .stage_saga(
            "saga-agent",
            no_comp_token,
            three_domain_steps(false, false),
        )
        .await
        .expect_err("missing compensation permission must fail preflight");
    assert!(matches!(err, SagaError::PreflightRejected { step: 0, .. }));

    // 3. 人間による abort_saga でステージング済みブランチが一括破棄される
    let staged2 = h
        .coordinator
        .stage_saga("saga-agent", token, three_domain_steps(false, false))
        .await
        .expect("stage2");
    let clean_abort = h
        .coordinator
        .abort_saga(staged2.saga_id, "alice", "operator cancelled")
        .await
        .expect("abort saga");
    assert!(matches!(
        clean_abort.status,
        SagaStatus::AbortedCleanly { .. }
    ));
    assert!(h.ledger.snapshot().shadow_branches.is_empty());
    assert!(h.inventory.snapshot().shadow_branches.is_empty());
    assert!(h.deploy.snapshot().shadow_branches.is_empty());

    h.shutdown().await;
}
