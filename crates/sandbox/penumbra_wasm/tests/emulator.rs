//! The emulator tier behind `SandboxBackend` (ADR-0090 / ADR-0102). The "emulators" here are small WAT
//! modules that exercise the ABI and every limit; no real CPU emulator is bundled.
//! Cranelift JIT / tokio are not supported under Miri.

use penumbra_capability::env::ManualClock;
use penumbra_capability::storage::{ImageStorage, MemoryImageStorage};
use penumbra_capability::{
    CapabilityAuthority, CapabilityManifest, CapabilityToken, SideEffectLevel,
};
use penumbra_demo::WorkspaceDomain;
use penumbra_guest_abi::codes::{HOST_RC_MEMORY_OOB, HOST_RC_PARSE_ERROR};
use penumbra_guest_abi::wire::{Request, encode_request};
use penumbra_sandbox::{
    EmulationPolicy, ImageFormat, NetworkHandle, SandboxBackend, SandboxError, SandboxImage,
    SandboxLimits, SandboxRegistry, SandboxReport, SandboxSpec, SandboxTier, VfsHandle,
    WorkloadClass,
};
use penumbra_store::{OsCoreStore, StoreHandle};
use penumbra_wasm::emulator::parts;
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
            (import "penumbra_emu_v2" "memory_mib" (func $memory_mib (result i32)))
            (import "penumbra_emu_v2" "part_size" (func $size (param i32 i32) (result i64)))
            (import "penumbra_emu_v2" "part_read" (func $read (param i32 i32 i64 i32 i32) (result i32)))
            (import "penumbra_emu_v2" "console_write" (func $console (param i32 i32) (result i32)))
            (import "penumbra_emu_v2" "guest_call" (func $call (param i32 i32) (result i32)))
            (import "penumbra_emu_v2" "guest_reply" (func $reply (param i32 i32) (result i32)))
            (import "penumbra_emu_v2" "clock_now_ms" (func $now (result i64)))
            (memory (export "memory") 2)
            {data}
            (func (export "penumbra_emu_v2_run") (result i32) {body}))"#
    )
}

fn emulator(body: &str) -> String {
    emulator_with("", body)
}

/// An emulator that prints the whole kernel (part 2).
const PRINT_KERNEL: &str = r"
    (local $n i32)
    (local.set $n (call $read (i32.const 2) (i32.const 0) (i64.const 0) (i32.const 1024)
        (i32.wrap_i64 (call $size (i32.const 2) (i32.const 0)))))
    (drop (call $console (i32.const 1024) (local.get $n)))
    (i32.const 0)";

/// A manifest whose kernel is `vmlinux` and whose only disk is `root.img`.
fn manifest(extra: &serde_json::Value) -> Vec<u8> {
    let mut json =
        serde_json::json!({ "kernel": "vmlinux", "rootfs": "root.img", "boot_args": "x" });
    let object = json.as_object_mut().expect("an object");
    object.extend(extra.as_object().expect("an object").clone());
    json.to_string().into_bytes()
}

fn images(kernel: &[u8]) -> Arc<dyn ImageStorage> {
    Arc::new(
        MemoryImageStorage::new()
            .with_file("vmlinux", kernel)
            .with_file("root.img", *b"root disk")
            .with_file("data.img", *b"data disk")
            .with_file("loader", *b"firmware")
            .with_file("initrd", *b"ram disk"),
    )
}

fn backend(
    fx: &Fixture,
    config: EmulatorConfig,
    wat: &str,
) -> EmulatedWasmBackend<WorkspaceDomain> {
    backend_with(fx, config, wat, images(b"booting"))
}

fn backend_with(
    fx: &Fixture,
    config: EmulatorConfig,
    wat: &str,
    images: Arc<dyn ImageStorage>,
) -> EmulatedWasmBackend<WorkspaceDomain> {
    EmulatedWasmBackend::new(
        config,
        wat.as_bytes(),
        fx.store.clone(),
        images,
        penumbra_hal::env::system().clock,
    )
    .expect("emulator loads")
}

fn spec(fx: &Fixture, cpu_budget: u64) -> SandboxSpec {
    SandboxSpec {
        image: SandboxImage {
            format: ImageFormat::DiskImage,
            bytes: manifest(&serde_json::json!({})),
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

async fn run(wat: &str) -> Result<SandboxReport, SandboxError> {
    let fx = fixture();
    let backend = backend(&fx, EmulatorConfig::default(), wat);
    backend.start(spec(&fx, FUEL)).await?.run().await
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
        &emulator(PRINT_KERNEL),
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
        .start(spec(&fx, FUEL))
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
        .start(spec(&fx, FUEL))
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
        .start(spec(&fx, FUEL))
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
        "(call $read (i32.const 2) (i32.const 0) (i64.const -1) (i32.const 0) (i32.const 1))",
        "(call $read (i32.const 2) (i32.const 0) (i64.const 0) (i32.const 131071) (i32.const 7))",
        "(call $call (i32.const 131071) (i32.const 8))",
    ] {
        let report = run(&emulator(body)).await.unwrap();
        assert_eq!(report.return_code, Some(HOST_RC_MEMORY_OOB), "{body}");
        assert!(report.outcome.is_err());
    }
}

/// A body that prints each of `parts` followed by `|`, and returns the guest's RAM size.
fn print_parts(parts: &[(i32, i32)]) -> String {
    let mut body = String::from("(local $n i32)");
    for (part, index) in parts {
        write!(
            body,
            "(local.set $n (call $read (i32.const {part}) (i32.const {index}) (i64.const 0) \
                 (i32.const 1024) (i32.const 1024)))
             (drop (call $console (i32.const 1024) (local.get $n)))
             (drop (call $console (i32.const 0) (i32.const 1)))"
        )
        .expect("writing to a String");
    }
    body.push_str("(call $memory_mib)");
    emulator_with(r#"(data (i32.const 0) "|")"#, &body)
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn every_part_of_the_manifest_reaches_the_emulator() {
    let fx = fixture();
    let wat = print_parts(&[
        (parts::ARCH, 0),
        (parts::FIRMWARE, 0),
        (parts::KERNEL, 0),
        (parts::INITRD, 0),
        (parts::DISK, 0),
        (parts::DISK, 1),
        (parts::BOOT_ARGS, 0),
        (parts::CONSOLE_AFTER, 0),
        (parts::CONSOLE_INPUT, 0),
    ]);
    let mut spec = spec(&fx, FUEL);
    spec.image.bytes = manifest(&serde_json::json!({
        "arch": "riscv64",
        "firmware": "loader",
        "initrd": "initrd",
        "extra_disks": ["data.img"],
        "memory_mib": 64,
        "console_script": { "after": "$ ", "input": "poweroff" },
    }));
    let report = backend(&fx, EmulatorConfig::default(), &wat)
        .start(spec)
        .await
        .unwrap()
        .run()
        .await
        .unwrap();
    assert_eq!(
        report.console.as_deref(),
        Some("riscv64|firmware|booting|ram disk|root disk|data disk|x|$ |poweroff|")
    );
    assert_eq!(report.return_code, Some(64));
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn reads_stop_at_the_end_of_a_part_and_absent_parts_are_reported() {
    for (body, expected) in [
        // Past the end: nothing is copied.
        (
            "(call $read (i32.const 2) (i32.const 0) (i64.const 100) (i32.const 0) (i32.const 8))",
            0,
        ),
        // Over the end: only what is there.
        (
            "(call $read (i32.const 2) (i32.const 0) (i64.const 4) (i32.const 0) (i32.const 8))",
            3,
        ),
        // No initrd, no third disk, no such part.
        (
            "(i32.wrap_i64 (call $size (i32.const 3) (i32.const 0)))",
            -1,
        ),
        (
            "(i32.wrap_i64 (call $size (i32.const 4) (i32.const 1)))",
            -1,
        ),
        (
            "(i32.wrap_i64 (call $size (i32.const 99) (i32.const 0)))",
            -1,
        ),
        (
            "(call $read (i32.const 3) (i32.const 0) (i64.const 0) (i32.const 0) (i32.const 8))",
            HOST_RC_PARSE_ERROR,
        ),
    ] {
        let report = run(&emulator(body)).await.unwrap();
        assert_eq!(report.return_code, Some(expected), "{body}");
    }
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn images_this_tier_cannot_run_are_rejected_before_anything_runs() {
    let fx = fixture();
    let backend = backend(&fx, EmulatorConfig::default(), &emulator("(i32.const 0)"));
    let json = |value: serde_json::Value| value.to_string().into_bytes();
    for (name, bytes) in [
        ("not a manifest", b"booting".to_vec()),
        (
            "missing file",
            json(serde_json::json!({ "kernel": "gone", "rootfs": "root.img", "boot_args": "" })),
        ),
        (
            "outside the store",
            json(
                serde_json::json!({ "kernel": "../vmlinux", "rootfs": "root.img", "boot_args": "" }),
            ),
        ),
        ("two CPUs", manifest(&serde_json::json!({ "vcpus": 2 }))),
    ] {
        let mut spec = spec(&fx, FUEL);
        spec.image.bytes = bytes;
        let err = backend.start(spec).await.unwrap_err();
        assert!(
            matches!(err, SandboxError::ImageRejected(_)),
            "{name}: {err:?}"
        );
    }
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
    let console = run(&emulator(body)).await.unwrap().console.unwrap();
    assert_eq!(console.len(), penumbra_wasm::emulator::CONSOLE_CAPACITY);
    assert_eq!(console.matches('b').count(), 40000);
}

#[tokio::test]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn fuel_exhaustion_is_a_typed_error() {
    let err = run(&emulator("(loop $l (br $l)) (i32.const 0)"))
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
        .start(spec(&fx, u64::MAX))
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
        .start(spec(&fx, FUEL))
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
            .start(spec(&fx, fuel))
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
    let err = run(&emulator("unreachable")).await.unwrap_err();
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
        EmulatedWasmBackend::new(
            config,
            wat.as_bytes(),
            fx.store.clone(),
            images(b""),
            penumbra_hal::env::system().clock,
        )
        .unwrap_err()
    };
    let default = EmulatorConfig::default();

    let wasi = r#"(module
        (import "wasi_snapshot_preview1" "fd_write" (func (param i32 i32 i32 i32) (result i32)))
        (memory (export "memory") 1)
        (func (export "penumbra_emu_v2_run") (result i32) (i32.const 0)))"#;
    assert!(matches!(
        load(wasi, default),
        WasmSandboxError::InstantiateFailed(_)
    ));

    let wrong_signature = r#"(module
        (memory (export "memory") 1)
        (func (export "penumbra_emu_v2_run")))"#;
    assert!(matches!(
        load(wrong_signature, default),
        WasmSandboxError::EntryNotFound(_)
    ));

    let no_memory = r#"(module (func (export "penumbra_emu_v2_run") (result i32) (i32.const 0)))"#;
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

    // A module built for the first version of the ABI.
    let old = r#"(module
        (import "penumbra_emu_v1" "image_size" (func (result i64)))
        (memory (export "memory") 1)
        (func (export "penumbra_emu_v1_run") (result i32) (i32.const 0)))"#;
    assert!(matches!(
        load(old, default),
        WasmSandboxError::EntryNotFound(_) | WasmSandboxError::InstantiateFailed(_)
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

    let mut wrong_format = spec(&fx, FUEL);
    wrong_format.image.format = ImageFormat::WasmCoreModule;
    assert!(matches!(
        backend.start(wrong_format).await.unwrap_err(),
        SandboxError::UnsupportedImage { .. }
    ));

    let mut with_vfs = spec(&fx, FUEL);
    with_vfs.vfs = Some(VfsHandle::default());
    assert!(matches!(
        backend.start(with_vfs).await.unwrap_err(),
        SandboxError::Backend(_)
    ));

    let mut with_network = spec(&fx, FUEL);
    with_network.network = Some(NetworkHandle {
        allowed_hosts: vec!["example.com".into()],
        gateway_id: None,
    });
    assert!(matches!(
        backend.start(with_network).await.unwrap_err(),
        SandboxError::Backend(_)
    ));
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn the_clock_is_the_injected_one() {
    let fx = fixture();
    // Printable bytes only, because the console is read back as text.
    let clock = Arc::new(ManualClock::new(0x4142_4344));
    let print_clock = emulator(
        r"
    (i64.store (i32.const 0) (call $now))
    (drop (call $console (i32.const 0) (i32.const 8)))
    (i32.const 0)",
    );
    let backend = EmulatedWasmBackend::new(
        EmulatorConfig::default(),
        print_clock.as_bytes(),
        fx.store.clone(),
        images(b""),
        clock.clone(),
    )
    .expect("emulator loads");
    // The clock is read when the emulator asks, not when the backend or the session is made.
    let session = backend.start(spec(&fx, FUEL)).await.expect("starts");
    clock.advance(1);

    let report = session.run().await.expect("runs");
    assert_eq!(report.return_code, Some(0));
    assert_eq!(report.console.as_deref(), Some("ECBA\0\0\0\0"));
}
