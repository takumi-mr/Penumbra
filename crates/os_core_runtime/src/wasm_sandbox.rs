use crate::capability::CapabilityToken;
use crate::core_types::StateDomain;
use crate::runtime_model::{BranchId, DispatchOutcome, StoreError};
use crate::store::StoreHandle;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use wasmtime::{Caller, Config, Engine, Linker, Module, Store, Trap};

/// Wasm ホスト関数 `os_mcp.dispatch_action` の戻り値コード。
pub const HOST_RC_OK: i32 = 0;
pub const HOST_RC_AWAITING_APPROVAL: i32 = 1;
pub const HOST_RC_MEMORY_OOB: i32 = -1;
pub const HOST_RC_PARSE_ERROR: i32 = -2;
pub const HOST_RC_CAPABILITY_DENIED: i32 = -3;
pub const HOST_RC_GUARD_FAILED: i32 = -4;
pub const HOST_RC_INTERNAL_ERROR: i32 = -5;

#[derive(Debug, Error)]
pub enum WasmSandboxError {
    #[error("wasmtime engine initialization failed: {0}")]
    EngineInit(String),
    #[error("wasm module compilation failed: {0}")]
    CompileFailed(String),
    #[error("wasm instantiation failed: {0}")]
    InstantiateFailed(String),
    #[error("guest execution trapped due to CPU fuel exhaustion (limit: {fuel_limit})")]
    OutOfFuel { fuel_limit: u64 },
    #[error("guest execution trapped: {0}")]
    Trap(String),
    #[error("entry function '{0}' not found or wrong signature")]
    EntryNotFound(String),
    #[error("blocking worker task failed: {0}")]
    TaskJoin(String),
}

/// ホスト側のみに封じ込められる Wasm インスタンス実行コンテキスト。
/// ゲスト線形メモリには `CapabilityToken` の文字列や秘密鍵を一切渡さない。
struct WasmHostState<D: StateDomain> {
    agent_id: String,
    bound_token: CapabilityToken,
    active_branch: Option<BranchId>,
    store_handle: StoreHandle<D>,
    rt_handle: tokio::runtime::Handle,
    last_response: Vec<u8>,
    dispatched_count: u32,
}

/// Wasm サンドボックス実行結果レポート。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WasmRunReport {
    pub return_code: i32,
    pub fuel_limit: u64,
    pub fuel_consumed: u64,
    pub active_branch: Option<BranchId>,
    pub dispatched_count: u32,
    pub last_response_json: Option<serde_json::Value>,
}

/// ゲストが `os_mcp.dispatch_action` に渡すコマンド JSON。
#[derive(Debug, Deserialize)]
struct GuestToolCommand {
    tool: String,
    #[serde(default)]
    args: serde_json::Value,
}

/// Wasm ゲスト実行時の設定パラメータ。
#[derive(Debug, Clone)]
pub struct GuestRunConfig {
    pub fuel_limit: u64,
    pub agent_id: String,
    pub bound_token: CapabilityToken,
    pub initial_branch: Option<BranchId>,
    pub entry_fn: String,
}

/// 第2層：Wasmtime サンドボックス実行エンジン。
/// - Fuel 制限による決定論的 CPU 上限（無限ループ `DoS` 遮断）
/// - AOT 事前コンパイル（`precompile_*` / `load_precompiled`）による高速インスタンス化
/// - ホスト関数ゲートウェイを介した Object-Capability 注入
#[derive(Clone)]
pub struct WasmSandboxEngine {
    engine: Engine,
}

impl std::fmt::Debug for WasmSandboxEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WasmSandboxEngine")
            .field("consume_fuel", &true)
            .finish_non_exhaustive()
    }
}

impl WasmSandboxEngine {
    pub fn new() -> Result<Self, WasmSandboxError> {
        let mut config = Config::new();
        config.consume_fuel(true);
        let engine =
            Engine::new(&config).map_err(|e| WasmSandboxError::EngineInit(e.to_string()))?;
        Ok(Self { engine })
    }

    /// WAT テキストまたは Wasm バイナリをコンパイルして共有可能な `Module` を生成する。
    pub fn compile(&self, wasm_or_wat: &[u8]) -> Result<Module, WasmSandboxError> {
        Module::new(&self.engine, wasm_or_wat)
            .map_err(|e| WasmSandboxError::CompileFailed(e.to_string()))
    }

    /// AOT（事前コンパイル）を実行し、再利用可能なシリアライズ済みネイティブ機械語バイト列を生成する。
    pub fn precompile(&self, wasm_or_wat: &[u8]) -> Result<Vec<u8>, WasmSandboxError> {
        self.engine
            .precompile_module(wasm_or_wat)
            .map_err(|e| WasmSandboxError::CompileFailed(e.to_string()))
    }

    /// AOT 事前コンパイル済みバイト列から高速に `Module` をロードする。
    ///
    /// # Safety
    /// `bytes` は同一設定の `WasmSandboxEngine::precompile` が生成した信頼済みデータであること。
    pub unsafe fn load_precompiled(&self, bytes: &[u8]) -> Result<Module, WasmSandboxError> {
        // SAFETY: 呼び出し元が `WasmSandboxEngine::precompile` 由来の信頼済みバイト列であることを保証する。
        unsafe { Module::deserialize(&self.engine, bytes) }
            .map_err(|e| WasmSandboxError::CompileFailed(e.to_string()))
    }

    /// Wasm ゲストを Blocking Pool 上で隔離実行する。
    /// ゲストへ渡す `CapabilityToken` はホスト側 `Store<WasmHostState>` に封じ込められ、
    /// ゲストの線形メモリからは一切読み取れない。
    pub async fn run_guest<D: StateDomain>(
        &self,
        module: Module,
        config: GuestRunConfig,
        store_handle: StoreHandle<D>,
    ) -> Result<WasmRunReport, WasmSandboxError> {
        let engine = self.engine.clone();
        let GuestRunConfig {
            fuel_limit,
            agent_id,
            bound_token,
            initial_branch,
            entry_fn,
        } = config;
        let rt_handle = tokio::runtime::Handle::current();

        tokio::task::spawn_blocking(move || {
            let mut linker: Linker<WasmHostState<D>> = Linker::new(&engine);

            // ホスト関数1: os_mcp.dispatch_action(ptr, len) -> i32
            linker
                .func_wrap(
                    "os_mcp",
                    "dispatch_action",
                    |mut caller: Caller<'_, WasmHostState<D>>, ptr: i32, len: i32| -> i32 {
                        if ptr < 0 || len < 0 {
                            return HOST_RC_MEMORY_OOB;
                        }
                        let Some(wasmtime::Extern::Memory(memory)) = caller.get_export("memory")
                        else {
                            return HOST_RC_MEMORY_OOB;
                        };
                        let start = ptr as usize;
                        let Some(end) = start.checked_add(len as usize) else {
                            return HOST_RC_MEMORY_OOB;
                        };
                        let data = memory.data(&caller);
                        if end > data.len() {
                            return HOST_RC_MEMORY_OOB;
                        }
                        let raw_cmd = data[start..end].to_vec();

                        let cmd: GuestToolCommand = match serde_json::from_slice(&raw_cmd) {
                            Ok(c) => c,
                            Err(err) => {
                                caller.data_mut().last_response = serde_json::to_vec(
                                    &serde_json::json!({"error": format!("invalid json: {err}")}),
                                )
                                .unwrap_or_default();
                                return HOST_RC_PARSE_ERROR;
                            }
                        };

                        let action = match D::parse_mcp_call(&cmd.tool, cmd.args) {
                            Ok(act) => act,
                            Err(err) => {
                                caller.data_mut().last_response = serde_json::to_vec(
                                    &serde_json::json!({"error": format!("parse_mcp_call failed: {err}")}),
                                )
                                .unwrap_or_default();
                                return HOST_RC_PARSE_ERROR;
                            }
                        };

                        let host = caller.data();
                        let agent_id = host.agent_id.clone();
                        let token = host.bound_token.clone();
                        let branch = host.active_branch;
                        let handle = host.store_handle.clone();
                        let rt = host.rt_handle.clone();

                        let dispatch_res =
                            rt.block_on(handle.dispatch_agent(agent_id, token, branch, action));

                        let host_mut = caller.data_mut();
                        host_mut.dispatched_count += 1;

                        match dispatch_res {
                            Ok(outcome) => {
                                let rc = match &outcome {
                                    DispatchOutcome::IsolatedInShadow { branch_id, .. } => {
                                        host_mut.active_branch = Some(*branch_id);
                                        HOST_RC_OK
                                    }
                                    DispatchOutcome::AwaitingApproval { branch_id, .. } => {
                                        host_mut.active_branch = Some(*branch_id);
                                        HOST_RC_AWAITING_APPROVAL
                                    }
                                    _ => HOST_RC_OK,
                                };
                                host_mut.last_response =
                                    serde_json::to_vec(&outcome).unwrap_or_default();
                                rc
                            }
                            Err(err) => {
                                let rc = match &err {
                                    StoreError::CapabilityDenied(_) => HOST_RC_CAPABILITY_DENIED,
                                    StoreError::GuardFailed(_) => HOST_RC_GUARD_FAILED,
                                    _ => HOST_RC_INTERNAL_ERROR,
                                };
                                host_mut.last_response = serde_json::to_vec(
                                    &serde_json::json!({"error": err.to_string()}),
                                )
                                .unwrap_or_default();
                                rc
                            }
                        }
                    },
                )
                .map_err(|e| WasmSandboxError::InstantiateFailed(e.to_string()))?;

            // ホスト関数2: os_mcp.read_state(out_ptr, out_cap) -> i32
            linker
                .func_wrap(
                    "os_mcp",
                    "read_state",
                    |mut caller: Caller<'_, WasmHostState<D>>, out_ptr: i32, out_cap: i32| -> i32 {
                        if out_ptr < 0 || out_cap < 0 {
                            return HOST_RC_MEMORY_OOB;
                        }
                        let snap = caller.data().store_handle.read_view().snapshot();
                        let active_branch = caller.data().active_branch;
                        let payload = match active_branch
                            .and_then(|id| snap.shadow_branches.get(&id))
                        {
                            Some(branch) => serde_json::to_vec(&serde_json::json!({
                                "revision": snap.revision.0,
                                "branch_id": branch.branch_id,
                                "state": branch.draft_state,
                                "computed": branch.draft_computed,
                            })),
                            None => serde_json::to_vec(&serde_json::json!({
                                "revision": snap.revision.0,
                                "state": snap.main_state,
                                "computed": snap.main_computed,
                            })),
                        };
                        let Ok(bytes) = payload else {
                            return HOST_RC_INTERNAL_ERROR;
                        };
                        if bytes.len() > out_cap as usize {
                            return -(bytes.len() as i32);
                        }
                        let Some(wasmtime::Extern::Memory(memory)) = caller.get_export("memory")
                        else {
                            return HOST_RC_MEMORY_OOB;
                        };
                        let start = out_ptr as usize;
                        let Some(end) = start.checked_add(bytes.len()) else {
                            return HOST_RC_MEMORY_OOB;
                        };
                        let mem_data = memory.data_mut(&mut caller);
                        if end > mem_data.len() {
                            return HOST_RC_MEMORY_OOB;
                        }
                        mem_data[start..end].copy_from_slice(&bytes);
                        bytes.len() as i32
                    },
                )
                .map_err(|e| WasmSandboxError::InstantiateFailed(e.to_string()))?;

            // ホスト関数3: os_mcp.read_last_response(out_ptr, out_cap) -> i32
            linker
                .func_wrap(
                    "os_mcp",
                    "read_last_response",
                    |mut caller: Caller<'_, WasmHostState<D>>, out_ptr: i32, out_cap: i32| -> i32 {
                        if out_ptr < 0 || out_cap < 0 {
                            return HOST_RC_MEMORY_OOB;
                        }
                        let bytes = caller.data().last_response.clone();
                        if bytes.len() > out_cap as usize {
                            return -(bytes.len() as i32);
                        }
                        let Some(wasmtime::Extern::Memory(memory)) = caller.get_export("memory")
                        else {
                            return HOST_RC_MEMORY_OOB;
                        };
                        let start = out_ptr as usize;
                        let Some(end) = start.checked_add(bytes.len()) else {
                            return HOST_RC_MEMORY_OOB;
                        };
                        let mem_data = memory.data_mut(&mut caller);
                        if end > mem_data.len() {
                            return HOST_RC_MEMORY_OOB;
                        }
                        mem_data[start..end].copy_from_slice(&bytes);
                        bytes.len() as i32
                    },
                )
                .map_err(|e| WasmSandboxError::InstantiateFailed(e.to_string()))?;

            let host_state = WasmHostState {
                agent_id,
                bound_token,
                active_branch: initial_branch,
                store_handle,
                rt_handle,
                last_response: Vec::new(),
                dispatched_count: 0,
            };

            let mut store = Store::new(&engine, host_state);
            store
                .set_fuel(fuel_limit)
                .map_err(|e| WasmSandboxError::InstantiateFailed(e.to_string()))?;

            let instance = linker
                .instantiate(&mut store, &module)
                .map_err(|e| WasmSandboxError::InstantiateFailed(e.to_string()))?;

            let func = instance
                .get_typed_func::<(), i32>(&mut store, &entry_fn)
                .map_err(|_| WasmSandboxError::EntryNotFound(entry_fn.clone()))?;

            let return_code = match func.call(&mut store, ()) {
                Ok(rc) => rc,
                Err(err) => {
                    if let Some(Trap::OutOfFuel) = err.downcast_ref::<Trap>() {
                        return Err(WasmSandboxError::OutOfFuel { fuel_limit });
                    }
                    return Err(WasmSandboxError::Trap(err.to_string()));
                }
            };

            let fuel_remaining = store.get_fuel().unwrap_or(0);
            let fuel_consumed = fuel_limit.saturating_sub(fuel_remaining);
            let data = store.into_data();
            let last_response_json = if data.last_response.is_empty() {
                None
            } else {
                serde_json::from_slice(&data.last_response).ok()
            };

            Ok(WasmRunReport {
                return_code,
                fuel_limit,
                fuel_consumed,
                active_branch: data.active_branch,
                dispatched_count: data.dispatched_count,
                last_response_json,
            })
        })
        .await
        .map_err(|e| WasmSandboxError::TaskJoin(e.to_string()))?
    }
}
