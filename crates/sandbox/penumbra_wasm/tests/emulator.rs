//! The emulator tier behind `SandboxBackend` (ADR-0090). The "emulators" here are small WAT
//! modules that exercise the ABI and every limit; no real CPU emulator is bundled.
//! Cranelift JIT / tokio are not supported under Miri.

use penumbra_capability::{
    CapabilityAuthority, CapabilityManifest, CapabilityToken, SideEffectLevel,
};
use penumbra_demo::WorkspaceDomain;
use penumbra_guest_abi::codes::HOST_RC_MEMORY_OOB;
use penumbra_guest_abi::wire::{Request, encode_request};
use penumbra_sandbox::{
    EmulationPolicy, ImageFormat, NetworkHandle, SandboxBackend, SandboxError, SandboxImage,
    SandboxLimits, SandboxRegistry, SandboxReport, SandboxSpec, SandboxTier, VfsHandle,
    WorkloadClass,
};
use penumbra_store::{OsCoreStore, StoreHandle};
use penumbra_wasm::{EmulatedWasmBackend, EmulatorConfig, WasmSandboxError};
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

const FUEL: u64 = 10_000_000;

struct Fixture {
    store: StoreHandle<WorkspaceDomain>,
    token: CapabilityToken,
}

fn fixture() -> Fixture {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let (store, _task) = OsCoreStore::<WorkspaceDomain>::spawn(auth.clone(), 1, 128);
    let token = auth.approve_manifest(&CapabilityManifest {
        task_name: "Emulator Test".to_string(),
        justification: "Run a guest on the emulator tier".to_string(),
        requested_subject: "emu-bot".to_string(),
        requested_actions: ["workspace.inspect_summary", "workspace.set_release_note"]
            .into_iter()
            .map(String::from)
            .collect(),
        resource_prefix: "/workspace".to_string(),
        max_side_effect: SideEffectLevel::Reversible,
        ttl_ms: 60_000,
        max_effect_budget: 10,
    });
    Fixture { store, token }
}

/// A module with every import of the ABI, two pages of memory and the given entry body.
fn emulator_with(data: &str, body: &str) -> String {
    format!(
        r#"(module
            (import "penumbra_emu_v1" "image_size" (func $image_size (result i64)))
            (import "penumbra_emu_v1" "image_read" (func $image_read (param i64 i32 i32) (result i32)))
            (import "penumbra_emu_v1" "console_write" (func $console (param i32 i32) (result i32)))
            (import "penumbra_emu_v1" "guest_call" (func $call (param i32 i32) (result i32)))
            (import "penumbra_emu_v1" "guest_reply" (func $reply (param i32 i32) (result i32)))
            (memory (export "memory") 2)
            {data}
            (func (export "penumbra_emu_v1_run") (result i32) {body}))"#
    )
}

fn emulator(body: &str) -> String {
    emulator_with("", body)
}

/// An emulator that loads the whole image and prints it.
const PRINT_IMAGE: &str = r"
    (local $n i32)
    (local.set $n (call $image_read (i64.const 0) (i32.const 1024) (i32.wrap_i64 (call $image_size))))
    (drop (call $console (i32.const 1024) (local.get $n)))
    (i32.const 0)";

fn backend(
    fx: &Fixture,
    config: EmulatorConfig,
    wat: &str,
) -> EmulatedWasmBackend<WorkspaceDomain> {
    EmulatedWasmBackend::new(config, wat.as_bytes(), fx.store.clone()).expect("emulator loads")
}

fn spec(fx: &Fixture, image: &[u8], cpu_budget: u64) -> SandboxSpec {
    SandboxSpec {
        image: SandboxImage {
            format: ImageFormat::DiskImage,
            bytes: image.to_vec(),
        },
        agent_id: "emu-bot".into(),
        token: fx.token.clone(),
        initial_branch: None,
        limits: SandboxLimits { cpu_budget },
        entry: String::new(),
        vfs: None,
        network: None,
    }
}

async fn run(wat: &str, image: &[u8]) -> Result<SandboxReport, SandboxError> {
    let fx = fixture();
    let backend = backend(&fx, EmulatorConfig::default(), wat);
    backend.start(spec(&fx, image, FUEL)).await?.run().await
}

fn wat_bytes(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, b| {
        write!(out, "\\{b:02x}").expect("writing to a String");
        out
    })
}

/// An emulator whose guest makes one `dispatch-action` call. It returns 0 if the reply could be
/// read back in full.
fn calling_emulator(tool: &str, args_json: &str) -> String {
    let request = encode_request(
        1,
        &Request::DispatchAction {
            tool: tool.into(),
            args_json: args_json.into(),
        },
    );
    let data = format!(r#"(data (i32.const 0) "{}")"#, wat_bytes(&request));
    emulator_with(
        &data,
        &format!(
            r"(local $n i32)
            (local.set $n (call $call (i32.const 0) (i32.const {})))
            (drop (call $reply (i32.const 65536) (i32.const 65536)))
            (drop (call $console (i32.const 65536) (local.get $n)))
            (i32.ne (call $reply (i32.const 65536) (i32.const 65536)) (local.get $n))",
            request.len()
        ),
    )
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn the_emulator_tier_is_used_only_when_the_policy_allows_it() {
    let fx = fixture();
    let mut registry = SandboxRegistry::new();
    registry.register(Arc::new(backend(
        &fx,
        EmulatorConfig::default(),
        &emulator(PRINT_IMAGE),
    )));

    let refused = registry
        .select(WorkloadClass::OsClass, EmulationPolicy::Refuse)
        .unwrap_err();
    assert!(matches!(refused, SandboxError::NoSuitableTier { .. }));

    let chosen = registry
        .select(WorkloadClass::OsClass, EmulationPolicy::Allow)
        .unwrap();
    assert_eq!(chosen.tier(), SandboxTier::EmulatedWasm);
    let status = registry.status();
    assert!(status[0].caveat.as_deref().unwrap().contains("slower"));

    let report = chosen
        .start(spec(&fx, b"booting", FUEL))
        .await
        .unwrap()
        .run()
        .await
        .unwrap();
    assert_eq!(report.tier, SandboxTier::EmulatedWasm);
    assert_eq!(report.outcome, Ok(()));
    assert_eq!(report.console.as_deref(), Some("booting"));
    assert!(report.cpu_consumed > 0 && report.cpu_consumed <= FUEL);
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn a_guest_call_is_isolated_in_a_shadow_branch() {
    let fx = fixture();
    let wat = calling_emulator("workspace.set_release_note", r#"{"note":"from-emulator"}"#);
    let report = backend(&fx, EmulatorConfig::default(), &wat)
        .start(spec(&fx, b"", FUEL))
        .await
        .unwrap()
        .run()
        .await
        .unwrap();

    assert_eq!(report.outcome, Ok(()));
    assert_eq!(report.dispatched_count, 1);
    let branch = report.active_branch.expect("the write is isolated");
    let snapshot = fx.store.read_view().snapshot();
    assert_eq!(
        snapshot.shadow_branches[&branch].draft_state.release_note,
        "from-emulator"
    );
    assert_ne!(snapshot.main_state.release_note, "from-emulator");
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn a_guest_call_outside_the_capability_changes_nothing() {
    let fx = fixture();
    let wat = calling_emulator("workspace.add_task", r#"{"id":"T-9","title":"x"}"#);
    let report = backend(&fx, EmulatorConfig::default(), &wat)
        .start(spec(&fx, b"", FUEL))
        .await
        .unwrap()
        .run()
        .await
        .unwrap();

    // The call was well formed (it reached the store) and the reply carries the refusal.
    assert_eq!(report.dispatched_count, 1);
    let console = report.console.unwrap();
    assert!(console.to_lowercase().contains("capability"), "{console:?}");
    assert_eq!(report.active_branch, None);
    assert_eq!(report.last_response_json, None);
    assert!(fx.store.read_view().snapshot().shadow_branches.is_empty());
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn out_of_bounds_pointers_are_refused() {
    for body in [
        "(call $console (i32.const 131070) (i32.const 3))",
        "(call $console (i32.const -1) (i32.const 2))",
        "(call $console (i32.const 0) (i32.const -1))",
        "(call $image_read (i64.const -1) (i32.const 0) (i32.const 1))",
        "(call $image_read (i64.const 0) (i32.const 131071) (i32.const 8))",
        "(call $call (i32.const 131071) (i32.const 8))",
    ] {
        let report = run(&emulator(body), b"12345678").await.unwrap();
        assert_eq!(report.return_code, Some(HOST_RC_MEMORY_OOB), "{body}");
        assert!(report.outcome.is_err());
    }
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn reading_past_the_end_of_the_image_returns_zero() {
    let report = run(
        &emulator("(call $image_read (i64.const 100) (i32.const 0) (i32.const 8))"),
        b"abc",
    )
    .await
    .unwrap();
    assert_eq!(report.return_code, Some(0));
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn the_console_keeps_only_the_most_recent_output() {
    // Two writes of 40000 bytes: a run of 'a', then a run of 'b'.
    let body = r"
        (memory.fill (i32.const 0) (i32.const 97) (i32.const 40000))
        (drop (call $console (i32.const 0) (i32.const 40000)))
        (memory.fill (i32.const 0) (i32.const 98) (i32.const 40000))
        (call $console (i32.const 0) (i32.const 40000))";
    let console = run(&emulator(body), b"").await.unwrap().console.unwrap();
    assert_eq!(console.len(), penumbra_wasm::emulator::CONSOLE_CAPACITY);
    assert_eq!(console.matches('b').count(), 40000);
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn fuel_exhaustion_is_a_typed_error() {
    let err = run(&emulator("(loop $l (br $l)) (i32.const 0)"), b"")
        .await
        .unwrap_err();
    assert!(
        matches!(err, SandboxError::OutOfCpuBudget { limit: FUEL }),
        "{err:?}"
    );
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn the_wall_clock_limit_interrupts_a_guest_with_fuel_left() {
    let fx = fixture();
    let config = EmulatorConfig {
        max_wall_time: Duration::from_millis(100),
        ..EmulatorConfig::default()
    };
    let backend = backend(&fx, config, &emulator("(loop $l (br $l)) (i32.const 0)"));
    let err = backend
        .start(spec(&fx, b"", u64::MAX))
        .await
        .unwrap()
        .run()
        .await
        .unwrap_err();
    assert!(
        matches!(err, SandboxError::DeadlineExceeded { limit_ms: 100 }),
        "{err:?}"
    );
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn memory_cannot_grow_past_the_limit() {
    let fx = fixture();
    let config = EmulatorConfig {
        max_memory_bytes: 4 * 65536,
        ..EmulatorConfig::default()
    };
    // Growing to 4 pages works (the old size, 2, is returned); a fifth page does not (-1).
    let body = r"
        (if (i32.ne (memory.grow (i32.const 2)) (i32.const 2)) (then (return (i32.const 1))))
        (i32.ne (memory.grow (i32.const 1)) (i32.const -1))";
    let report = backend(&fx, config, &emulator(body))
        .start(spec(&fx, b"", FUEL))
        .await
        .unwrap()
        .run()
        .await
        .unwrap();
    assert_eq!(report.return_code, Some(0));
}

/// Prints "panic: no init", then does `then`.
fn failing_after_output(then: &str) -> String {
    emulator_with(
        r#"(data (i32.const 0) "panic: no init")"#,
        &format!("(drop (call $console (i32.const 0) (i32.const 14))) {then} (i32.const 0)"),
    )
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn the_console_of_a_failed_session_can_still_be_read() {
    let fx = fixture();
    let short = EmulatorConfig {
        max_wall_time: Duration::from_millis(100),
        ..EmulatorConfig::default()
    };
    let spin = "(loop $l (br $l))";
    for (config, fuel, then, expected) in [
        (EmulatorConfig::default(), FUEL, spin, "CPU budget"),
        (short, u64::MAX, spin, "wall-clock"),
        (EmulatorConfig::default(), FUEL, "unreachable", "trapped"),
    ] {
        let session = backend(&fx, config, &failing_after_output(then))
            .start(spec(&fx, b"", fuel))
            .await
            .unwrap();
        let console = session.console().expect("the emulator tier has a console");
        assert_eq!(console.snapshot(), "", "nothing has run yet");
        let err = session.run().await.unwrap_err();
        assert!(err.to_string().contains(expected), "{err}");
        assert_eq!(console.snapshot(), "panic: no init", "{err}");
    }
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn a_trap_is_a_typed_error() {
    let err = run(&emulator("unreachable"), b"").await.unwrap_err();
    assert!(matches!(err, SandboxError::GuestTrapped(_)), "{err:?}");
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn modules_outside_the_abi_are_rejected_before_anything_runs() {
    let fx = fixture();
    let load = |wat: &str, config: EmulatorConfig| {
        EmulatedWasmBackend::new(config, wat.as_bytes(), fx.store.clone()).unwrap_err()
    };
    let default = EmulatorConfig::default();

    let wasi = r#"(module
        (import "wasi_snapshot_preview1" "fd_write" (func (param i32 i32 i32 i32) (result i32)))
        (memory (export "memory") 1)
        (func (export "penumbra_emu_v1_run") (result i32) (i32.const 0)))"#;
    assert!(matches!(
        load(wasi, default),
        WasmSandboxError::InstantiateFailed(_)
    ));

    let wrong_signature = r#"(module
        (memory (export "memory") 1)
        (func (export "penumbra_emu_v1_run")))"#;
    assert!(matches!(
        load(wrong_signature, default),
        WasmSandboxError::EntryNotFound(_)
    ));

    let no_memory = r#"(module (func (export "penumbra_emu_v1_run") (result i32) (i32.const 0)))"#;
    assert!(matches!(
        load(no_memory, default),
        WasmSandboxError::InstantiateFailed(_)
    ));

    let small = EmulatorConfig {
        max_memory_bytes: 65536,
        ..default
    };
    assert!(matches!(
        load(&emulator("(i32.const 0)"), small),
        WasmSandboxError::InstantiateFailed(_)
    ));

    assert!(matches!(
        load("not wasm", default),
        WasmSandboxError::CompileFailed(_)
    ));
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn unsupported_requests_are_refused_rather_than_ignored() {
    let fx = fixture();
    let backend = backend(&fx, EmulatorConfig::default(), &emulator("(i32.const 0)"));

    let mut wrong_format = spec(&fx, b"", FUEL);
    wrong_format.image.format = ImageFormat::WasmCoreModule;
    assert!(matches!(
        backend.start(wrong_format).await.unwrap_err(),
        SandboxError::UnsupportedImage { .. }
    ));

    let mut with_vfs = spec(&fx, b"", FUEL);
    with_vfs.vfs = Some(VfsHandle::default());
    assert!(matches!(
        backend.start(with_vfs).await.unwrap_err(),
        SandboxError::Backend(_)
    ));

    let mut with_network = spec(&fx, b"", FUEL);
    with_network.network = Some(NetworkHandle {
        allowed_hosts: vec!["example.com".into()],
        gateway_id: None,
    });
    assert!(matches!(
        backend.start(with_network).await.unwrap_err(),
        SandboxError::Backend(_)
    ));
}
