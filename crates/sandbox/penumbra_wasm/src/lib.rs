//! Penumbra の Wasm サンドボックス（ADR-0007 / ADR-0025）。
//!
//! - `sandbox`: Wasmtime コアモジュールゲスト（Fuel による CPU 制限、ホスト側に封じ込めた `CapabilityToken`）
//! - `emulator`: ハードウェア仮想化がない環境の OS 系処理向けに、配備側が渡す CPU エミュレータの Wasm モジュールを動かす層（`EmulatedWasm`、ADR-0090）
//! - `component`: `wit/penumbra-os.wit` の `agent` ワールドに対する Component Model ゲスト

pub mod backend;
pub mod component;
pub mod emulator;
pub mod sandbox;

pub use backend::PureWasmBackend;
pub use component::{AGENT_ENTRY, ComponentRunConfig, ComponentRunReport, MCP_INTERFACE};
pub use emulator::{EMULATOR_ENTRY, EMULATOR_IMPORT_MODULE, EmulatedWasmBackend, EmulatorConfig};
pub use sandbox::{GuestRunConfig, WasmRunReport, WasmSandboxEngine, WasmSandboxError};
