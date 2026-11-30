// コアとランタイムは独立クレートへ分離済み（ADR-0030 / ADR-0033）。既存パスを保つため再エクスポートする。
pub use penumbra_capability as capability;
pub use penumbra_compositor::{frame_snapshot, gpu_compositor};
pub use penumbra_console as approval_console;
pub use penumbra_core::{core_types, risk};
pub use penumbra_demo as demo_domain;
pub use penumbra_mcp as mcp_router;
pub use penumbra_net as l7_gateway;
pub use penumbra_scene::{layout_engine, scene_ir};
pub use penumbra_shell as mini_app;
pub use penumbra_store as store;
pub use penumbra_store::workers;
pub use penumbra_vfs as vfs;
pub use penumbra_wasm::{component as wasm_component, sandbox as wasm_sandbox};

pub mod runtime_model;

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
pub use frame_snapshot::{
    CellMismatch, FRAME_SNAPSHOT_HEADER, FrameSignature, SnapshotDiff, SnapshotError,
    SnapshotTolerance,
};
pub use gpu_compositor::{
    CompositorError, CompositorStats, DirtyFrameTracker, GpuCompositor, RenderedFrame,
};
pub use l7_gateway::{
    ArgConstraint, AuthorizedCall, GatewayConfig, GatewayError, GatewayHandle, GatewayServerError,
    GrpcFrame, L7CheckRequest, L7PolicyEngine, L7Protocol, MethodPolicy, ProtoFile,
    ProtoParseError, ProtoRegistry, SemanticL7Gateway, WireError, build_tls_server_config,
    decode_grpc_frame, decode_protobuf_to_json, encode_capability_header, encode_grpc_frame,
    encode_json_to_protobuf, generate_mcp_tools, parse_proto,
};
pub use layout_engine::{
    ComputedNodeRect, HitTestResult, LayoutError, LayoutRect, LayoutSyncStats, RetainedLayoutEngine,
};
pub use mcp_router::{JsonRpcRequest, JsonRpcResponse, McpRouter};
pub use mini_app::{
    MiniAppCommand, MiniAppRuntime, MiniAppSessionState, route_pointer_click, run_mini_app_window,
};
pub use risk::{
    RiskAssessment, RiskDecision, RiskEvalContext, RiskEvaluator, RiskFactor, RiskPolicy,
};
pub use runtime_model::{
    BranchId, BranchStatus, DispatchOutcome, EffectId, Envelope, Origin, PendingEffect,
    ShadowBranch, Snapshot, StoreError, StoreEvent,
};
pub use scene_ir::{
    LAYER_MAIN, LAYER_SECURE_CHROME, LAYER_SHADOW_DIFF, LayerBuckets, QUAD_FLAG_ENABLED,
    QUAD_FLAG_HATCH_PATTERN, QUAD_FLAG_INTERACTIVE, QUAD_FLAG_SECURE_FRAME,
    QUAD_INSTANCE_BYTE_SIZE, QuadInstance, SceneDiffSummary, SceneError, SceneFrame,
    SceneIrBuilder, SecureChromeConfig, encode_instances_bytes,
};
pub use store::{EffectExecutor, OsCoreStore, StoreHandle};
pub use wasm_component::{AGENT_ENTRY, ComponentRunConfig, ComponentRunReport, MCP_INTERFACE};
pub use wasm_sandbox::{GuestRunConfig, WasmRunReport, WasmSandboxEngine, WasmSandboxError};
pub use workers::{McpReadView, parallel_compute_2, parallel_compute_3, parallel_map_slice};
