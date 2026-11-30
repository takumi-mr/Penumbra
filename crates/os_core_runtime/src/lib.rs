pub mod approval_console;
pub mod capability;
pub mod core_types;
pub mod demo_domain;
pub mod layout_engine;
pub mod mcp_router;
pub mod risk;
pub mod runtime_model;
pub mod store;
pub mod wasm_sandbox;
pub mod workers;

pub use approval_console::{
    ApprovalConsole, ApprovalConsoleServer, ConsoleCommand, ConsoleExecutionResult,
    parse_console_command, resolve_branch_id, run_console_client,
};
pub use capability::{
    CapabilityAuthority, CapabilityCheckRequest, CapabilityError, CapabilityManifest,
    CapabilityToken, Caveat, EffectiveGrant, SideEffectLevel,
};
pub use core_types::{
    ActionMeta, DiffEntry, DiffKind, HlcTimestamp, McpToolSpec, Revision, StateDiff, StateDomain,
    TransitionOutput, ViewNodeIr,
};
pub use layout_engine::{
    ComputedNodeRect, HitTestResult, LayoutError, LayoutRect, LayoutSyncStats, RetainedLayoutEngine,
};
pub use mcp_router::{JsonRpcRequest, JsonRpcResponse, McpRouter};
pub use risk::{
    RiskAssessment, RiskDecision, RiskEvalContext, RiskEvaluator, RiskFactor, RiskPolicy,
};
pub use runtime_model::{
    BranchId, BranchStatus, DispatchOutcome, EffectId, Envelope, Origin, PendingEffect,
    ShadowBranch, Snapshot, StoreError, StoreEvent,
};
pub use store::{OsCoreStore, StoreHandle};
pub use wasm_sandbox::{GuestRunConfig, WasmRunReport, WasmSandboxEngine, WasmSandboxError};
pub use workers::{McpReadView, parallel_compute_2, parallel_compute_3, parallel_map_slice};
