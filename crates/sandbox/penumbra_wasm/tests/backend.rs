//! The `PureWasm` tier behind `SandboxBackend` (ADR-0064).
//! Cranelift JIT / tokio are not supported under Miri.

use penumbra_capability::{CapabilityAuthority, CapabilityManifest, Caveat, SideEffectLevel};
use penumbra_demo::WorkspaceDomain;
use penumbra_sandbox::{
    EmulationPolicy, ImageFormat, NetworkHandle, SandboxError, SandboxImage, SandboxLimits,
    SandboxRegistry, SandboxSpec, SandboxTier, WorkloadClass,
};
use penumbra_store::OsCoreStore;
use penumbra_wasm::{PureWasmBackend, WasmSandboxEngine};
use std::sync::Arc;

const CMD: &str = r#"{"tool":"workspace.set_release_note","args":{"note":"via-backend"}}"#;

fn manifest() -> CapabilityManifest {
    CapabilityManifest {
        task_name: "Backend Test".to_string(),
        justification: "Run a guest through the sandbox backend".to_string(),
        requested_subject: "backend-bot".to_string(),
        requested_actions: ["workspace.inspect_summary", "workspace.set_release_note"]
            .into_iter()
            .map(String::from)
            .collect(),
        resource_prefix: "/workspace".to_string(),
        max_side_effect: SideEffectLevel::Reversible,
        ttl_ms: 60_000,
        max_effect_budget: 10,
    }
}

fn call_cmd() -> String {
    format!("(call $dispatch (i32.const 0) (i32.const {}))", CMD.len())
}

fn core_module(body: &str) -> String {
    let esc = CMD.replace('"', "\\\"");
    format!(
        r#"(module
            (import "os_mcp" "dispatch_action" (func $dispatch (param i32 i32) (result i32)))
            (memory (export "memory") 1)
            (data (i32.const 0) "{esc}")
            (func (export "run") (result i32) {body}))"#
    )
}

struct Fixture {
    registry: SandboxRegistry,
    token: penumbra_capability::CapabilityToken,
}

fn fixture() -> Fixture {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let (handle, _task) = OsCoreStore::<WorkspaceDomain>::spawn(auth.clone(), 1, 128);
    let engine = WasmSandboxEngine::new().expect("engine initializes");
    let mut registry = SandboxRegistry::new();
    registry.register(Arc::new(PureWasmBackend::new(engine, handle)));
    Fixture {
        registry,
        token: auth.approve_manifest(&manifest()),
    }
}

fn spec(fx: &Fixture, format: ImageFormat, bytes: String, cpu_budget: u64) -> SandboxSpec {
    SandboxSpec {
        image: SandboxImage {
            format,
            bytes: bytes.into_bytes(),
        },
        agent_id: "backend-bot".into(),
        token: fx.token.clone(),
        initial_branch: None,
        limits: SandboxLimits { cpu_budget },
        entry: "run".into(),
        vfs: None,
        network: None,
    }
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn core_module_runs_through_the_selected_backend() {
    let fx = fixture();
    let backend = fx
        .registry
        .select(WorkloadClass::ToolOrAgent, EmulationPolicy::Refuse)
        .unwrap();
    assert_eq!(backend.tier(), SandboxTier::PureWasm);

    let wat = core_module(&call_cmd());
    let session = backend
        .start(spec(&fx, ImageFormat::WasmCoreModule, wat, 1_000_000))
        .await
        .unwrap();
    assert_eq!(session.tier(), SandboxTier::PureWasm);
    let report = session.run().await.unwrap();

    assert_eq!(report.tier, SandboxTier::PureWasm);
    assert_eq!(report.return_code, Some(0));
    assert_eq!(report.dispatched_count, 1);
    assert!(
        report.active_branch.is_some(),
        "the write is isolated in a ShadowBranch"
    );
    assert!(report.cpu_consumed > 0 && report.cpu_consumed <= report.cpu_budget);
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn cpu_budget_exhaustion_is_a_typed_error() {
    let fx = fixture();
    let backend = fx
        .registry
        .select(WorkloadClass::ToolOrAgent, EmulationPolicy::Refuse)
        .unwrap();
    let wat = core_module("(loop $l (br $l)) (i32.const 0)");
    let session = backend
        .start(spec(&fx, ImageFormat::WasmCoreModule, wat, 10_000))
        .await
        .unwrap();
    let err = session.run().await.unwrap_err();
    assert!(
        matches!(err, SandboxError::OutOfCpuBudget { limit: 10_000 }),
        "{err:?}"
    );
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn a_capability_denial_still_happens_at_the_host_boundary() {
    let fx = fixture();
    let backend = fx
        .registry
        .select(WorkloadClass::ToolOrAgent, EmulationPolicy::Refuse)
        .unwrap();
    // Narrowed to read-only: the guest's write is denied by the host, not by the guest.
    let mut s = spec(
        &fx,
        ImageFormat::WasmCoreModule,
        core_module(&call_cmd()),
        1_000_000,
    );
    s.token = fx
        .token
        .attenuate(Caveat::MaxSideEffect(SideEffectLevel::ReadOnly))
        .unwrap();
    let report = backend.start(s).await.unwrap().run().await.unwrap();
    assert_eq!(
        report.return_code,
        Some(penumbra_wasm::sandbox::HOST_RC_CAPABILITY_DENIED)
    );
    assert!(report.active_branch.is_none());
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn bad_images_and_unsupported_formats_are_rejected_before_running() {
    let fx = fixture();
    let backend = fx
        .registry
        .select(WorkloadClass::ToolOrAgent, EmulationPolicy::Refuse)
        .unwrap();

    let bad = backend
        .start(spec(
            &fx,
            ImageFormat::WasmCoreModule,
            "not wasm".into(),
            1000,
        ))
        .await
        .unwrap_err();
    assert!(matches!(bad, SandboxError::ImageRejected(_)), "{bad:?}");

    let disk = backend
        .start(spec(&fx, ImageFormat::DiskImage, String::new(), 1000))
        .await
        .unwrap_err();
    assert!(matches!(
        disk,
        SandboxError::UnsupportedImage {
            tier: SandboxTier::PureWasm,
            format: ImageFormat::DiskImage
        }
    ));
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn a_requested_network_is_refused_rather_than_ignored() {
    let fx = fixture();
    let backend = fx
        .registry
        .select(WorkloadClass::ToolOrAgent, EmulationPolicy::Refuse)
        .unwrap();
    let wasm = || {
        spec(
            &fx,
            ImageFormat::WasmCoreModule,
            core_module(&call_cmd()),
            1_000_000,
        )
    };

    let mut with_hosts = wasm();
    with_hosts.network = Some(NetworkHandle {
        allowed_hosts: vec!["example.com".into()],
        gateway_id: None,
    });
    let err = backend.start(with_hosts).await.unwrap_err();
    assert!(matches!(err, SandboxError::Backend(_)), "{err:?}");

    // A handle that allows no host asks for no egress.
    let mut empty = wasm();
    empty.network = Some(NetworkHandle::default());
    backend.start(empty).await.unwrap();
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn os_class_work_is_refused_when_only_the_wasm_tier_exists() {
    let fx = fixture();
    let err = fx
        .registry
        .select(WorkloadClass::OsClass, EmulationPolicy::Allow)
        .unwrap_err();
    assert!(matches!(err, SandboxError::NoSuitableTier { .. }));
    let rows = fx.registry.status();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].tier, SandboxTier::PureWasm);
}

fn component_wat(tool: &str, args: &str) -> String {
    let tool_esc = tool.replace('\\', "\\\\").replace('"', "\\\"");
    let args_esc = args.replace('\\', "\\\\").replace('"', "\\\"");
    let tool_len = tool.len();
    let args_off = 256;
    let args_len = args.len();
    format!(
        r#"
(component
  (import "penumbra:os/mcp@0.1.0" (instance $mcp
    (export "dispatch-action" (func (param "tool" string) (param "args-json" string)
      (result (result (tuple bool string) (error (tuple s32 string))))))
    (export "read-state" (func (result string)))
  ))

  (core module $Libc
    (memory (export "memory") 1)
    (global $heap (mut i32) (i32.const 8192))
    (func (export "realloc") (param $old i32) (param $old_size i32) (param $align i32) (param $size i32) (result i32)
      (local $ptr i32)
      (local.set $ptr
        (i32.and
          (i32.add (global.get $heap) (i32.sub (local.get $align) (i32.const 1)))
          (i32.xor (i32.sub (local.get $align) (i32.const 1)) (i32.const -1))))
      (global.set $heap (i32.add (local.get $ptr) (local.get $size)))
      (local.get $ptr)))
  (core instance $libc (instantiate $Libc))

  (core func $dispatch_lowered (canon lower (func $mcp "dispatch-action")
    (memory (core memory $libc "memory")) (realloc (core func $libc "realloc"))))

  (core module $Main
    (import "env" "memory" (memory 1))
    (import "mcp" "dispatch-action" (func $dispatch (param i32 i32 i32 i32 i32)))
    (data (i32.const 0) "{tool_esc}")
    (data (i32.const {args_off}) "{args_esc}")
    (func (export "run") (result i32)
      (call $dispatch (i32.const 0) (i32.const {tool_len}) (i32.const {args_off}) (i32.const {args_len}) (i32.const 1024))
      (if (i32.load8_u (i32.const 1024))
        (then
          (i32.store8 (i32.const 1056) (i32.const 1))
          (i32.store (i32.const 1060) (i32.load (i32.const 1032)))
          (i32.store (i32.const 1064) (i32.load (i32.const 1036)))
          (return (i32.const 1056))))
      (i32.store8 (i32.const 1056) (i32.const 0))
      (i32.const 1056)))
  (core instance $main (instantiate $Main
    (with "env" (instance (export "memory" (memory $libc "memory"))))
    (with "mcp" (instance (export "dispatch-action" (func $dispatch_lowered))))))

  (func (export "run") (result (result (error string)))
    (canon lift (core func $main "run") (memory (core memory $libc "memory"))))
)
"#
    )
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn component_runs_through_the_selected_backend() {
    let fx = fixture();
    let backend = fx
        .registry
        .select(WorkloadClass::ToolOrAgent, EmulationPolicy::Refuse)
        .unwrap();
    let wat = component_wat(
        "workspace.set_release_note",
        r#"{"note":"via-component-backend"}"#,
    );
    let session = backend
        .start(spec(&fx, ImageFormat::WasmComponent, wat, 1_000_000))
        .await
        .unwrap();
    assert_eq!(session.tier(), SandboxTier::PureWasm);
    let report = session.run().await.unwrap();

    assert_eq!(report.tier, SandboxTier::PureWasm);
    assert_eq!(report.outcome, Ok(()));
    assert_eq!(report.return_code, None);
    assert_eq!(report.dispatched_count, 1);
    assert!(report.active_branch.is_some());
    assert!(report.cpu_consumed > 0 && report.cpu_consumed <= report.cpu_budget);
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn component_capability_denial_and_rejection_work_through_the_backend() {
    let fx = fixture();
    let backend = fx
        .registry
        .select(WorkloadClass::ToolOrAgent, EmulationPolicy::Refuse)
        .unwrap();

    let bad = backend
        .start(spec(
            &fx,
            ImageFormat::WasmComponent,
            "not a component".into(),
            1000,
        ))
        .await
        .unwrap_err();
    assert!(matches!(bad, SandboxError::ImageRejected(_)), "{bad:?}");

    let wat = component_wat(
        "workspace.set_release_note",
        r#"{"note":"should-be-denied"}"#,
    );
    let mut s = spec(&fx, ImageFormat::WasmComponent, wat, 1_000_000);
    s.token = fx
        .token
        .attenuate(Caveat::MaxSideEffect(SideEffectLevel::ReadOnly))
        .unwrap();
    let report = backend.start(s).await.unwrap().run().await.unwrap();
    assert!(report.outcome.is_err(), "{report:?}");
    assert!(report.active_branch.is_none());
}
