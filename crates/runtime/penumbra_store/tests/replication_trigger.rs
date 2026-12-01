//! 承認マージの複製ログに、状態を変える起点 Action が含まれること（ADR-0044）。
//!
//! リファレンスドメインの公開は起点 Action では状態を変えない（Effect の結果で変わる）ため、
//! 起点 Action を落としても気づけない。ここでは起点 Action で残高が減る最小の送金台帳で確かめる。
//! tokio ランタイムと P-256 演算を使うため Miri 非対象。

use penumbra_capability::attestation::DeviceRegistry;
use penumbra_capability::{CapabilityAuthority, CapabilityManifest, SideEffectLevel};
use penumbra_core::core_types::{
    ActionMeta, McpToolSpec, StateDiff, StateDomain, TransitionOutput, ViewNodeIr,
};
use penumbra_core::replication::{MainChange, StoreRole};
use penumbra_core::runtime_model::{DispatchOutcome, StoreEvent};
use penumbra_hal::signer::SoftwareSigner;
use penumbra_store::{EffectExecutor, OsCoreStore, StoreConfig};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio::time::{Duration, timeout};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
struct Ledger {
    balance: i64,
    in_flight: u32,
    confirmed: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum LedgerAction {
    Deposit {
        amount: i64,
    },
    /// 不可逆：遷移で残高を減らし、送金の Effect を出す。
    Transfer {
        amount: i64,
        to: String,
    },
}

#[derive(Debug)]
struct LedgerDomain;

impl StateDomain for LedgerDomain {
    type State = Ledger;
    type Computed = i64;
    type Action = LedgerAction;
    type Effect = String;
    type EffectResult = String;

    fn domain_name() -> &'static str {
        "ledger"
    }

    fn initial_state() -> Ledger {
        Ledger::default()
    }

    fn compute(state: &Ledger) -> i64 {
        state.balance
    }

    fn action_meta(action: &LedgerAction) -> ActionMeta {
        let (name, side_effect) = match action {
            LedgerAction::Deposit { .. } => ("ledger.deposit", SideEffectLevel::Reversible),
            LedgerAction::Transfer { .. } => ("ledger.transfer", SideEffectLevel::Irreversible),
        };
        ActionMeta {
            name: name.to_string(),
            resource: "/ledger".to_string(),
            side_effect,
            cost: 1,
            risk_score: 10,
            summary: format!("{action:?}"),
            external_destination: None,
            monetary_amount: None,
        }
    }

    fn check_guard(_: &Ledger, _: &i64, _: &LedgerAction) -> Result<(), String> {
        Ok(())
    }

    fn transition(state: &Ledger, action: &LedgerAction) -> TransitionOutput<Self> {
        let mut next = state.clone();
        let pending_effect = match action {
            LedgerAction::Deposit { amount } => {
                next.balance += amount;
                None
            }
            LedgerAction::Transfer { amount, to } => {
                next.balance -= amount;
                next.in_flight += 1;
                Some(to.clone())
            }
        };
        TransitionOutput {
            new_state: next,
            pending_effect,
            read_result: None,
        }
    }

    fn apply_effect_result(state: &Ledger, result: String) -> Ledger {
        let mut next = state.clone();
        next.in_flight -= 1;
        next.confirmed.push(result);
        next
    }

    fn diff_states(_: &Ledger, _: &Ledger) -> StateDiff {
        StateDiff::default()
    }

    fn project_mcp_tools(_: &Ledger, _: &i64) -> Vec<McpToolSpec> {
        Vec::new()
    }

    fn project_view(_: &Ledger, _: &i64, _: Option<(&Ledger, &i64)>, _: bool) -> ViewNodeIr {
        ViewNodeIr {
            id: "ledger".to_string(),
            kind: "root".to_string(),
            label: String::new(),
            enabled: true,
            layer_tag: 0,
            diff_badge: None,
            children: Vec::new(),
        }
    }

    fn parse_mcp_call(_: &str, _: serde_json::Value) -> Result<LedgerAction, String> {
        Err("not used".to_string())
    }
}

impl EffectExecutor for LedgerDomain {
    type Context = ();

    fn execute_effect(
        _ctx: std::sync::Arc<()>,
        effect: String,
        _cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>> {
        Box::pin(async move { Ok(format!("sent to {effect}")) })
    }
}

#[tokio::test]
#[cfg_attr(miri, ignore = "requires tokio runtime and P-256 arithmetic")]
async fn merged_branch_includes_the_state_changing_trigger_action() {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "edge",
        penumbra_hal::env::system(),
    ));
    let signer = SoftwareSigner::generate().expect("signer");
    let mut approval_devices = DeviceRegistry::new();
    approval_devices
        .register_signer("alice", &signer)
        .expect("register");
    let (primary, _) = OsCoreStore::<LedgerDomain>::spawn_with_config(
        auth.clone(),
        1,
        64,
        StoreConfig {
            approval_devices,
            ..StoreConfig::default()
        },
    );
    let (replica, _) = OsCoreStore::<LedgerDomain>::spawn_with_config(
        Arc::new(CapabilityAuthority::new_ephemeral(
            "cloud",
            penumbra_hal::env::system(),
        )),
        2,
        64,
        StoreConfig {
            role: StoreRole::Replica,
            ..StoreConfig::default()
        },
    );
    let mut log = primary.subscribe_replication();
    let mut events = primary.subscribe_events();
    let token = auth.approve_manifest(&CapabilityManifest {
        task_name: "ledger agent".to_string(),
        justification: "transfer".to_string(),
        requested_subject: "agent".to_string(),
        requested_actions: ["ledger.transfer"].into_iter().map(String::from).collect(),
        resource_prefix: "/ledger".to_string(),
        max_side_effect: SideEffectLevel::Irreversible,
        ttl_ms: 60_000,
        max_effect_budget: 20,
    });

    primary
        .dispatch_human("alice", LedgerAction::Deposit { amount: 100 })
        .await
        .expect("deposit");
    let DispatchOutcome::AwaitingApproval { branch_id, .. } = primary
        .dispatch_agent(
            "agent",
            token,
            None,
            LedgerAction::Transfer {
                amount: 30,
                to: "bob".to_string(),
            },
        )
        .await
        .expect("transfer request")
    else {
        panic!("transfer must await approval");
    };
    primary
        .approve_branch_with_signer("alice", branch_id, None, &signer)
        .await
        .expect("signed approval");
    timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(StoreEvent::EffectCompleted { .. }) = events.recv().await {
                break;
            }
        }
    })
    .await
    .expect("effect completes");

    let mut merged_actions = None;
    while let Ok(delta) = log.try_recv() {
        if let MainChange::BranchMerged { actions, .. } = &delta.change {
            merged_actions = Some(actions.len());
        }
        replica
            .apply_replication((*delta).clone())
            .await
            .expect("apply");
    }
    assert_eq!(merged_actions, Some(1), "the trigger action is replayed");
    let replicated = replica.snapshot();
    assert_eq!(replicated.main_state.balance, 70);
    assert_eq!(replicated.main_state.in_flight, 0);
    assert_eq!(
        replicated.main_state.confirmed,
        vec!["sent to bob".to_string()]
    );
    assert_eq!(replicated.main_state, primary.snapshot().main_state);
}
