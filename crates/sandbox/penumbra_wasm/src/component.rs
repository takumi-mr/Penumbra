//! Wasm Component Model（WIT）によるゲスト実行経路（ADR-0025）。
//!
//! ゲストは `wit/penumbra-os.wit` の `agent` ワールドに対してビルドされた Component であり、
//! ホストとのデータ授受は Canonical ABI（wasmtime）が境界検査付きで行う。
//! コアモジュール ABI（`WasmSandboxEngine::run_guest`）のような `(ptr, len)` の手動受け渡しは存在しない。
//!
//! `unsafe_code = "forbid"` を維持するため `wasmtime::component::bindgen!` は使用せず
//! （生成コードが `unsafe impl` / `unsafe {}` を含むため）、安全な `LinkerInstance::func_wrap` と
//! `Instance::get_typed_func` で WIT の関数シグネチャを手動で結線する。
//! WIT 側を変更した場合は、本ファイルの `MCP_INTERFACE` / `func_wrap` の型を必ず同期すること。

use crate::sandbox::{WasmSandboxEngine, WasmSandboxError};
use penumbra_capability::CapabilityToken;
use penumbra_core::core_types::StateDomain;
use penumbra_core::runtime_model::BranchId;
use penumbra_guest_abi::McpGateway;
use penumbra_store::StoreHandle;
use serde::{Deserialize, Serialize};
use wasmtime::component::{Component, Linker};
use wasmtime::{Store, StoreContextMut, Trap};

/// WIT `penumbra:os/mcp@0.1.0` インターフェースのインポート名。
pub const MCP_INTERFACE: &str = "penumbra:os/mcp@0.1.0";

/// WIT `agent` ワールドがエクスポートするエントリ関数名。
pub const AGENT_ENTRY: &str = "run";

/// WIT `dispatch-action` の戻り値 `result<tuple<bool, string>, tuple<s32, string>>`。
type DispatchActionResult = Result<(bool, String), (i32, String)>;

/// Component ゲスト実行時の設定パラメータ。
#[derive(Debug, Clone)]
pub struct ComponentRunConfig {
    pub fuel_limit: u64,
    pub agent_id: String,
    pub bound_token: CapabilityToken,
    pub initial_branch: Option<BranchId>,
}

/// Component ゲスト実行結果レポート。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComponentRunReport {
    /// ゲストの `run` が返した `result<_, string>`。
    pub guest_result: Result<(), String>,
    pub fuel_limit: u64,
    pub fuel_consumed: u64,
    pub active_branch: Option<BranchId>,
    pub dispatched_count: u32,
    pub last_outcome_json: Option<serde_json::Value>,
}

/// ホスト側のみに封じ込められる Component 実行コンテキスト。
/// `CapabilityToken` は WIT のどの関数の引数・戻り値にも現れず、ゲストからは観測できない。
/// 2 つの呼び出しの実装は microVM 層と共通のゲートウェイにある（ADR-0066）。
struct ComponentHostState<D: StateDomain> {
    gateway: McpGateway<D>,
    rt_handle: tokio::runtime::Handle,
}

impl<D: StateDomain> ComponentHostState<D> {
    /// WIT `dispatch-action` の実装。
    fn dispatch_action(&mut self, tool: &str, args_json: &str) -> DispatchActionResult {
        match self
            .rt_handle
            .block_on(self.gateway.dispatch_action(tool, args_json))
        {
            Ok(reply) => Ok((reply.awaiting_approval, reply.outcome_json)),
            Err(e) => Err((e.code, e.message)),
        }
    }

    /// WIT `read-state` の実装（アクティブな `ShadowBranch` があればその draft、なければ Main）。
    fn read_state(&self) -> String {
        self.gateway.read_state()
    }
}

impl WasmSandboxEngine {
    /// WAT テキストまたはバイナリの Wasm Component をコンパイルする。
    pub fn compile_component(&self, wasm_or_wat: &[u8]) -> Result<Component, WasmSandboxError> {
        Component::new(&self.engine, wasm_or_wat)
            .map_err(|e| WasmSandboxError::CompileFailed(e.to_string()))
    }

    /// Component を AOT 事前コンパイルし、キャッシュ・配布用のシリアライズ済みバイト列を生成する。
    pub fn precompile_component(&self, wasm_or_wat: &[u8]) -> Result<Vec<u8>, WasmSandboxError> {
        self.engine
            .precompile_component(wasm_or_wat)
            .map_err(|e| WasmSandboxError::CompileFailed(e.to_string()))
    }

    /// WIT `agent` ワールドの Component ゲストを Blocking Pool 上で隔離実行する。
    /// Fuel 制限・`CapabilityToken` のホスト封じ込めはコアモジュール経路と同一。
    pub async fn run_component_guest<D: StateDomain>(
        &self,
        component: Component,
        config: ComponentRunConfig,
        store_handle: StoreHandle<D>,
    ) -> Result<ComponentRunReport, WasmSandboxError> {
        let engine = self.engine.clone();
        let ComponentRunConfig {
            fuel_limit,
            agent_id,
            bound_token,
            initial_branch,
        } = config;
        let rt_handle = tokio::runtime::Handle::current();

        tokio::task::spawn_blocking(move || {
            let mut linker: Linker<ComponentHostState<D>> = Linker::new(&engine);
            {
                let mut mcp = linker
                    .instance(MCP_INTERFACE)
                    .map_err(|e| WasmSandboxError::InstantiateFailed(e.to_string()))?;
                mcp.func_wrap(
                    "dispatch-action",
                    |mut store: StoreContextMut<'_, ComponentHostState<D>>,
                     (tool, args_json): (String, String)|
                     -> wasmtime::Result<(DispatchActionResult,)> {
                        Ok((store.data_mut().dispatch_action(&tool, &args_json),))
                    },
                )
                .map_err(|e| WasmSandboxError::InstantiateFailed(e.to_string()))?;
                mcp.func_wrap(
                    "read-state",
                    |store: StoreContextMut<'_, ComponentHostState<D>>,
                     (): ()|
                     -> wasmtime::Result<(String,)> {
                        Ok((store.data().read_state(),))
                    },
                )
                .map_err(|e| WasmSandboxError::InstantiateFailed(e.to_string()))?;
            }

            let host_state = ComponentHostState {
                gateway: McpGateway::new(agent_id, bound_token, initial_branch, store_handle),
                rt_handle,
            };
            let mut store = Store::new(&engine, host_state);
            store
                .set_fuel(fuel_limit)
                .map_err(|e| WasmSandboxError::InstantiateFailed(e.to_string()))?;

            let instance = linker
                .instantiate(&mut store, &component)
                .map_err(|e| WasmSandboxError::InstantiateFailed(e.to_string()))?;
            let run = instance
                .get_typed_func::<(), (Result<(), String>,)>(&mut store, AGENT_ENTRY)
                .map_err(|_| WasmSandboxError::EntryNotFound(AGENT_ENTRY.to_string()))?;

            let (guest_result,) = run.call(&mut store, ()).map_err(|err| {
                if let Some(Trap::OutOfFuel) = err.downcast_ref::<Trap>() {
                    WasmSandboxError::OutOfFuel { fuel_limit }
                } else {
                    WasmSandboxError::Trap(format!("{err:?}"))
                }
            })?;
            run.post_return(&mut store)
                .map_err(|e| WasmSandboxError::Trap(e.to_string()))?;

            let fuel_remaining = store.get_fuel().unwrap_or(0);
            let data = store.into_data();
            Ok(ComponentRunReport {
                guest_result,
                fuel_limit,
                fuel_consumed: fuel_limit.saturating_sub(fuel_remaining),
                active_branch: data.gateway.active_branch(),
                dispatched_count: data.gateway.dispatched_count(),
                last_outcome_json: data
                    .gateway
                    .last_outcome_json()
                    .and_then(|s| serde_json::from_str(s).ok()),
            })
        })
        .await
        .map_err(|e| WasmSandboxError::TaskJoin(e.to_string()))?
    }
}
