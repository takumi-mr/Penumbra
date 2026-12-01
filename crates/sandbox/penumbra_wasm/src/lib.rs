//! Penumbra の Wasm サンドボックス（ADR-0007 / ADR-0025）。
//!
//! - `sandbox`: Wasmtime コアモジュールゲスト（Fuel による CPU 制限、ホスト側に封じ込めた `CapabilityToken`）
//! - `component`: `wit/penumbra-os.wit` の `agent` ワールドに対する Component Model ゲスト

pub mod backend;
pub mod component;
pub mod sandbox;

pub use backend::PureWasmBackend;
pub use component::{AGENT_ENTRY, ComponentRunConfig, ComponentRunReport, MCP_INTERFACE};
pub use sandbox::{GuestRunConfig, WasmRunReport, WasmSandboxEngine, WasmSandboxError};
