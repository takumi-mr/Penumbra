//! The Wasmtime tier as a [`SandboxBackend`] (`PureWasm`, ADR-0060 / ADR-0064).
//!
//! A thin adapter over [`WasmSandboxEngine`]: it compiles the image when the session starts, so a
//! bad image is rejected before anything runs, and maps engine errors onto the shared
//! [`SandboxError`]. The `CapabilityToken` goes straight into the host-side `Store`.

use crate::component::ComponentRunConfig;
use crate::sandbox::{GuestRunConfig, WasmSandboxEngine, WasmSandboxError};
use penumbra_core::core_types::StateDomain;
use penumbra_sandbox::{
    BoxFuture, ImageFormat, SandboxBackend, SandboxError, SandboxReport, SandboxSession,
    SandboxSpec, SandboxTier, TierAvailability,
};
use penumbra_store::StoreHandle;
use wasmtime::Module;
use wasmtime::component::Component;

const FORMATS: &[ImageFormat] = &[ImageFormat::WasmCoreModule, ImageFormat::WasmComponent];

fn map_error(err: WasmSandboxError) -> SandboxError {
    match err {
        WasmSandboxError::OutOfFuel { fuel_limit } => {
            SandboxError::OutOfCpuBudget { limit: fuel_limit }
        }
        WasmSandboxError::Trap(msg) => SandboxError::GuestTrapped(msg),
        WasmSandboxError::CompileFailed(msg) => SandboxError::ImageRejected(msg),
        other => SandboxError::Backend(other.to_string()),
    }
}

/// The portable Wasm tier. Always available once constructed.
pub struct PureWasmBackend<D: StateDomain> {
    engine: WasmSandboxEngine,
    store_handle: StoreHandle<D>,
}

impl<D: StateDomain> PureWasmBackend<D> {
    #[must_use]
    pub fn new(engine: WasmSandboxEngine, store_handle: StoreHandle<D>) -> Self {
        Self {
            engine,
            store_handle,
        }
    }
}

impl<D: StateDomain> std::fmt::Debug for PureWasmBackend<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PureWasmBackend").finish_non_exhaustive()
    }
}

impl<D: StateDomain> SandboxBackend for PureWasmBackend<D> {
    fn tier(&self) -> SandboxTier {
        SandboxTier::PureWasm
    }

    fn availability(&self) -> TierAvailability {
        TierAvailability::Available
    }

    fn supported_formats(&self) -> &'static [ImageFormat] {
        FORMATS
    }

    fn start(
        &self,
        spec: SandboxSpec,
    ) -> BoxFuture<'_, Result<Box<dyn SandboxSession>, SandboxError>> {
        Box::pin(async move {
            let SandboxSpec {
                image,
                agent_id,
                token,
                initial_branch,
                limits,
                entry,
                vfs: _,
                network,
            } = spec;
            // Refused rather than ignored, so no caller believes something is attached.
            if network.is_some_and(|n| !n.allowed_hosts.is_empty()) {
                return Err(SandboxError::Backend(
                    "the PureWasm tier has no network egress yet".into(),
                ));
            }
            let program = match image.format {
                ImageFormat::WasmCoreModule => Program::Core {
                    module: self.engine.compile(&image.bytes).map_err(map_error)?,
                    config: GuestRunConfig {
                        fuel_limit: limits.cpu_budget,
                        agent_id,
                        bound_token: token,
                        initial_branch,
                        entry_fn: entry,
                    },
                },
                ImageFormat::WasmComponent => Program::Component {
                    component: self
                        .engine
                        .compile_component(&image.bytes)
                        .map_err(map_error)?,
                    config: ComponentRunConfig {
                        fuel_limit: limits.cpu_budget,
                        agent_id,
                        bound_token: token,
                        initial_branch,
                    },
                },
                format @ ImageFormat::DiskImage => {
                    return Err(SandboxError::UnsupportedImage {
                        tier: SandboxTier::PureWasm,
                        format,
                    });
                }
            };
            Ok(Box::new(WasmSession {
                engine: self.engine.clone(),
                store_handle: self.store_handle.clone(),
                program,
            }) as Box<dyn SandboxSession>)
        })
    }
}

enum Program {
    Core {
        module: Module,
        config: GuestRunConfig,
    },
    Component {
        component: Component,
        config: ComponentRunConfig,
    },
}

struct WasmSession<D: StateDomain> {
    engine: WasmSandboxEngine,
    store_handle: StoreHandle<D>,
    program: Program,
}

impl<D: StateDomain> std::fmt::Debug for WasmSession<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The token lives in `program`; never print it.
        f.debug_struct("WasmSession").finish_non_exhaustive()
    }
}

impl<D: StateDomain> SandboxSession for WasmSession<D> {
    fn tier(&self) -> SandboxTier {
        SandboxTier::PureWasm
    }

    fn run(self: Box<Self>) -> BoxFuture<'static, Result<SandboxReport, SandboxError>> {
        Box::pin(async move {
            let Self {
                engine,
                store_handle,
                program,
            } = *self;
            match program {
                Program::Core { module, config } => {
                    let report = engine
                        .run_guest(module, config, store_handle)
                        .await
                        .map_err(map_error)?;
                    Ok(SandboxReport {
                        tier: SandboxTier::PureWasm,
                        outcome: Ok(()),
                        return_code: Some(report.return_code),
                        cpu_budget: report.fuel_limit,
                        cpu_consumed: report.fuel_consumed,
                        active_branch: report.active_branch,
                        dispatched_count: report.dispatched_count,
                        last_response_json: report.last_response_json,
                        console: None,
                    })
                }
                Program::Component { component, config } => {
                    let report = engine
                        .run_component_guest(component, config, store_handle)
                        .await
                        .map_err(map_error)?;
                    Ok(SandboxReport {
                        tier: SandboxTier::PureWasm,
                        outcome: report.guest_result,
                        return_code: None,
                        cpu_budget: report.fuel_limit,
                        cpu_consumed: report.fuel_consumed,
                        active_branch: report.active_branch,
                        dispatched_count: report.dispatched_count,
                        last_response_json: report.last_outcome_json,
                        console: None,
                    })
                }
            }
        })
    }
}
