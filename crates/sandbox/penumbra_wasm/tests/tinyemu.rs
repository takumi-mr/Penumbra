//! `TinyEMU` booting Linux on the emulator tier (ADR-0091).
//!
//! These tests need the emulator and a guest image, which are built with Nix, not by Cargo:
//! `nix build .#tinyemu-demo`, then point `PENUMBRA_TINYEMU_DIR` at the result (an image store
//! with `tinyemu.wasm` and the manifest `linux.json`), or run `task emulator-test`.
//!
//! Without the variable the tests print a note and pass, so ordinary CI is unaffected.
//! Run in release mode to measure: `cargo test --release ... -- --nocapture`.

use penumbra_capability::storage::{ImageStorage, MemoryImageStorage};
use penumbra_capability::{CapabilityAuthority, CapabilityManifest, SideEffectLevel};
use penumbra_demo::WorkspaceDomain;
use penumbra_hal::storage::HostImageStorage;
use penumbra_sandbox::{
    ImageFormat, SandboxBackend, SandboxImage, SandboxLimits, SandboxSpec, SandboxTier,
};
use penumbra_store::OsCoreStore;
use penumbra_wasm::{EmulatedWasmBackend, EmulatorConfig};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

const ENV: &str = "PENUMBRA_TINYEMU_DIR";

async fn run(
    manifest: Vec<u8>,
    emulator: &[u8],
    images: Arc<dyn ImageStorage>,
) -> penumbra_sandbox::SandboxReport {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let (store, _task) = OsCoreStore::<WorkspaceDomain>::spawn(auth.clone(), 1, 128);
    let token = auth.approve_manifest(&CapabilityManifest {
        task_name: "TinyEMU".to_string(),
        justification: "Boot Linux on the emulator tier".to_string(),
        requested_subject: "emu-bot".to_string(),
        requested_actions: std::iter::once("workspace.inspect_summary".to_string()).collect(),
        resource_prefix: "/workspace".to_string(),
        max_side_effect: SideEffectLevel::Reversible,
        ttl_ms: 600_000,
        max_effect_budget: 10,
    });

    let started = Instant::now();
    let backend = EmulatedWasmBackend::new(
        EmulatorConfig::default(),
        emulator,
        store,
        images,
        penumbra_hal::env::system().clock,
    )
    .expect("the emulator module matches the ABI");
    eprintln!("compiled the emulator in {:.2?}", started.elapsed());

    let session = backend
        .start(SandboxSpec {
            image: SandboxImage {
                format: ImageFormat::DiskImage,
                bytes: manifest,
            },
            agent_id: "emu-bot".into(),
            token,
            initial_branch: None,
            limits: SandboxLimits {
                cpu_budget: u64::MAX,
            },
            entry: String::new(),
            vfs: None,
            network: None,
        })
        .await
        .expect("the session starts");
    let started = Instant::now();
    let console = session.console().expect("the emulator tier has a console");
    let report = session.run().await.unwrap_or_else(|err| {
        panic!(
            "{err}; the console showed:
{}",
            console.snapshot()
        );
    });
    eprintln!(
        "ran in {:.2?}, fuel consumed {}",
        started.elapsed(),
        report.cpu_consumed
    );
    report
}

fn artifacts() -> Option<PathBuf> {
    let dir = std::env::var_os(ENV).map(PathBuf::from);
    if dir.is_none() {
        eprintln!("skipped: set {ENV} to run the TinyEMU tests");
    }
    dir
}

fn host_images(dir: &Path) -> Arc<dyn ImageStorage> {
    Arc::new(HostImageStorage::new(dir).expect("image store"))
}

/// The demo's files in memory, plus one more.
fn memory_images(dir: &Path, name: &str, bytes: Vec<u8>) -> Arc<dyn ImageStorage> {
    let mut images = MemoryImageStorage::new().with_file(name, bytes);
    for name in ["bbl64.bin", "kernel-riscv64.bin", "root-riscv64.bin"] {
        images = images.with_file(name, std::fs::read(dir.join(name)).expect(name));
    }
    Arc::new(images)
}

fn demo(dir: &Path) -> (Vec<u8>, Vec<u8>) {
    let emulator = std::fs::read(dir.join("tinyemu.wasm")).expect("tinyemu.wasm");
    let manifest = std::fs::read(dir.join("linux.json")).expect("linux.json");
    (emulator, manifest)
}

/// The demo's manifest with some fields replaced.
fn changed(manifest: &[u8], fields: &serde_json::Value) -> Vec<u8> {
    let mut json: serde_json::Value = serde_json::from_slice(manifest).expect("a manifest");
    for (key, value) in fields.as_object().expect("an object") {
        json[key] = value.clone();
    }
    json.to_string().into_bytes()
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn linux_boots_runs_shell_commands_and_powers_off() {
    let Some(dir) = artifacts() else { return };
    let (emulator, manifest) = demo(&dir);

    let report = run(manifest, &emulator, host_images(&dir)).await;
    let console = report
        .console
        .expect("the emulator tier returns the console");
    eprintln!("{console}");

    assert_eq!(report.tier, SandboxTier::EmulatedWasm);
    assert_eq!(report.outcome, Ok(()), "{console}");
    assert!(
        console.contains("riscv64 GNU/Linux"),
        "uname ran in the guest"
    );
    assert!(
        console.contains("loop-done-2000"),
        "the shell loop finished"
    );
    // 30 virtual seconds of sleep: only possible if idle time is skipped, since there is no clock.
    assert!(
        console.contains("slept-42"),
        "the guest woke from its sleep"
    );
    // What was written to the disk is read back from it, after the guest's cache is dropped.
    assert!(console.contains("disk-kept-42"), "{console}");
    assert!(console.contains("powered off: instructions="));
    assert!(
        !console.contains("idle_skipped=0\n"),
        "the idle time was skipped"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn further_disks_are_attached_after_the_root_disk() {
    let Some(dir) = artifacts() else { return };
    let (emulator, manifest) = demo(&dir);
    let mut data = b"marker-on-the-second-disk\n".to_vec();
    data.resize(1 << 17, 0);
    let manifest = changed(
        &manifest,
        &serde_json::json!({
            "extra_disks": ["data.img"],
            "console_script": { "after": "~ # ", "input": "head -n 1 /dev/vdb\npoweroff -f\n" },
        }),
    );

    let report = run(manifest, &emulator, memory_images(&dir, "data.img", data)).await;
    let console = report.console.expect("console");
    assert_eq!(report.outcome, Ok(()), "{console}");
    assert!(console.contains("marker-on-the-second-disk"), "{console}");
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn a_machine_this_emulator_does_not_provide_is_reported_by_it() {
    let Some(dir) = artifacts() else { return };
    let (emulator, manifest) = demo(&dir);

    for fields in [
        serde_json::json!({ "arch": "x86_64" }),
        serde_json::json!({ "firmware": null }),
        serde_json::json!({ "memory_mib": 600 }),
        serde_json::json!({ "initrd": "bbl64.bin" }),
        serde_json::json!({ "extra_disks": ["bbl64.bin", "bbl64.bin", "bbl64.bin", "bbl64.bin"] }),
    ] {
        let report = run(changed(&manifest, &fields), &emulator, host_images(&dir)).await;
        assert_eq!(
            report.return_code,
            Some(2),
            "{fields}: {:?}",
            report.console
        );
    }
}
