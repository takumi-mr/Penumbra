//! `TinyEMU` booting Linux on the emulator tier (ADR-0091).
//!
//! These tests need the emulator and a guest image, which are built with Nix, not by Cargo:
//! `nix build .#tinyemu-demo`, then point `PENUMBRA_TINYEMU_DIR` at the result (a directory with
//! `tinyemu.wasm` and `linux.img`), or run `task emulator-test`.
//!
//! Without the variable the tests print a note and pass, so ordinary CI is unaffected.
//! Run in release mode to measure: `cargo test --release ... -- --nocapture`.

use penumbra_capability::{CapabilityAuthority, CapabilityManifest, SideEffectLevel};
use penumbra_demo::WorkspaceDomain;
use penumbra_sandbox::{
    ImageFormat, SandboxBackend, SandboxImage, SandboxLimits, SandboxSpec, SandboxTier,
};
use penumbra_store::OsCoreStore;
use penumbra_wasm::{EmulatedWasmBackend, EmulatorConfig};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

const ENV: &str = "PENUMBRA_TINYEMU_DIR";

async fn run(image: Vec<u8>, emulator: &[u8]) -> penumbra_sandbox::SandboxReport {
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
    let backend = EmulatedWasmBackend::new(EmulatorConfig::default(), emulator, store)
        .expect("the emulator module matches the ABI");
    eprintln!("compiled the emulator in {:.2?}", started.elapsed());

    let session = backend
        .start(SandboxSpec {
            image: SandboxImage {
                format: ImageFormat::DiskImage,
                bytes: image,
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

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn linux_boots_runs_shell_commands_and_powers_off() {
    let Some(dir) = artifacts() else { return };
    let emulator = std::fs::read(dir.join("tinyemu.wasm")).expect("tinyemu.wasm");
    let image = std::fs::read(dir.join("linux.img")).expect("linux.img");

    let report = run(image, &emulator).await;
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
async fn a_malformed_image_is_reported_by_the_emulator() {
    let Some(dir) = artifacts() else { return };
    let emulator = std::fs::read(dir.join("tinyemu.wasm")).expect("tinyemu.wasm");
    let image = std::fs::read(dir.join("linux.img")).expect("linux.img");

    let mut huge_section = image.clone();
    huge_section[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
    for bad in [b"not an image".to_vec(), image[..64].to_vec(), huge_section] {
        let report = run(bad, &emulator).await;
        assert_eq!(report.return_code, Some(2), "{:?}", report.console);
    }
}
