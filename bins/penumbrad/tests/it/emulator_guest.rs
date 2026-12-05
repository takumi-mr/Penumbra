//! A Linux guest on the emulator tier edits the host's VFS through the guest agent (ADR-0092).
//!
//! Needs `PENUMBRA_TINYEMU_DIR`: an image store with `tinyemu.wasm` and the manifests
//! `agent.json`, `clock.json` and `bad-frame.json`, which `task emulator-test` builds. Without it the tests print a note and pass.

use penumbra_capability::env::{Clock, ManualClock};
use penumbra_capability::{
    CapabilityAuthority, CapabilityManifest, CapabilityToken, Caveat, SideEffectLevel,
};
use penumbra_hal::storage::{HostDirectoryStorage, HostImageStorage};
use penumbra_sandbox::{
    ImageFormat, SandboxBackend, SandboxImage, SandboxLimits, SandboxReport, SandboxSpec,
};
use penumbra_store::{OsCoreStore, StoreConfig, StoreHandle};
use penumbra_vfs::{VfsAction, VfsContext, VfsDomain};
use penumbra_wasm::{EmulatedWasmBackend, EmulatorConfig};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

const ENV: &str = "PENUMBRA_TINYEMU_DIR";
const NOTES: &str = "hello from the host\nsecond line\n";
/// Larger than any buffer on the way, and every byte value, including the ones a terminal would
/// interpret.
const BLOB_LEN: usize = 96 * 1024;

fn blob() -> Vec<u8> {
    (0..=u8::MAX).cycle().take(BLOB_LEN).collect()
}

struct Fixture {
    backend: EmulatedWasmBackend<VfsDomain>,
    store: StoreHandle<VfsDomain>,
    token: CapabilityToken,
    dir: PathBuf,
}

async fn fixture() -> Option<Fixture> {
    fixture_with(penumbra_hal::env::system().clock).await
}

/// `clock` is what the emulator is given; the store keeps the system's.
async fn fixture_with(clock: Arc<dyn Clock>) -> Option<Fixture> {
    let Some(dir) = std::env::var_os(ENV).map(PathBuf::from) else {
        eprintln!("skipped: set {ENV} to run the emulator guest tests");
        return None;
    };
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let storage = HostDirectoryStorage::new(std::env::temp_dir()).expect("storage");
    let (store, _task) = OsCoreStore::<VfsDomain>::spawn_with_context(
        auth.clone(),
        1,
        64,
        StoreConfig::default(),
        VfsContext::with_storage(Arc::new(storage)),
    );
    let seed = [
        VfsAction::WriteFile {
            path: "notes.txt".into(),
            content: NOTES.into(),
            base_hash: None,
        },
        VfsAction::WriteBinaryFile {
            path: "blob.bin".into(),
            content_base64: base64(&blob()),
            base_hash: None,
        },
    ];
    for action in seed {
        store.dispatch_human("human", action).await.expect("seed");
    }
    let token = auth.approve_manifest(&CapabilityManifest {
        task_name: "Emulated guest edits files".into(),
        justification: "a tool in an emulated Linux edits the VFS".into(),
        requested_subject: "emu-agent".into(),
        requested_actions: [
            "vfs.list_files",
            "vfs.read_file",
            "vfs.write_file",
            "vfs.write_binary_file",
            "vfs.delete_file",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        resource_prefix: "/vfs".into(),
        max_side_effect: SideEffectLevel::Reversible,
        ttl_ms: 600_000,
        max_effect_budget: 100,
    });
    let emulator = std::fs::read(dir.join("tinyemu.wasm")).expect("tinyemu.wasm");
    let images = Arc::new(HostImageStorage::new(&dir).expect("image store"));
    let backend = EmulatedWasmBackend::new(
        EmulatorConfig::default(),
        &emulator,
        store.clone(),
        images,
        clock,
    )
    .expect("the emulator module matches the ABI");
    Some(Fixture {
        backend,
        store,
        token,
        dir,
    })
}

/// Standard base64, to seed a binary file.
fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let mut word = [0_u8; 4];
        word[1..=chunk.len()].copy_from_slice(chunk);
        let word = u32::from_be_bytes(word);
        for i in 0..4 {
            if i <= chunk.len() {
                let sextet = (word >> (18 - 6 * i)) & 63;
                out.push(char::from(TABLE[sextet as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

async fn run(fx: &Fixture, image: &str, token: CapabilityToken) -> SandboxReport {
    let session = fx
        .backend
        .start(SandboxSpec {
            image: SandboxImage {
                format: ImageFormat::DiskImage,
                bytes: std::fs::read(fx.dir.join(image)).expect(image),
            },
            agent_id: "emu-agent".into(),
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
    let console = session.console().expect("the emulator tier has a console");
    let started = Instant::now();
    let report = session.run().await.unwrap_or_else(|err| {
        panic!("{err}; the console showed:\n{}", console.snapshot());
    });
    eprintln!(
        "{image} ran in {:.2?}\n{}",
        started.elapsed(),
        console.snapshot()
    );
    report
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn an_emulated_linux_edits_the_vfs_only_through_a_shadow_branch() {
    let Some(fx) = fixture().await else { return };
    let report = run(&fx, "agent.json", fx.token.clone()).await;
    let console = report.console.as_deref().expect("console");
    assert_eq!(report.outcome, Ok(()), "{console}");
    assert!(console.contains("agent-exit-0"), "{console}");

    let branch = report.active_branch.expect("the guest wrote to a branch");
    let snap = fx.store.snapshot();
    assert_eq!(snap.main_state.content("notes.txt"), Some(NOTES));
    assert_eq!(snap.main_state.content_bytes("blob.bin"), Some(&blob()[..]));
    assert_eq!(snap.main_state.content("INDEX.md"), None);

    let draft = &snap
        .shadow_branches
        .get(&branch)
        .expect("branch")
        .draft_state;
    assert_eq!(
        draft.content("notes.txt"),
        Some("HELLO FROM THE HOST\nSECOND LINE\n")
    );
    let mut reversed = blob();
    reversed.reverse();
    assert_eq!(draft.content_bytes("blob.bin"), Some(&reversed[..]));
    assert!(draft.content("INDEX.md").is_some());
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn a_read_only_token_lets_the_guest_read_but_every_change_is_refused() {
    let Some(fx) = fixture().await else { return };
    let read_only = fx
        .token
        .attenuate(Caveat::MaxSideEffect(SideEffectLevel::ReadOnly))
        .expect("attenuate");
    let report = run(&fx, "agent.json", read_only).await;
    let console = report.console.as_deref().expect("console");
    // The machine powers off cleanly; it is the agent in it that failed.
    assert_eq!(report.outcome, Ok(()), "{console}");
    assert!(console.contains("REJECTED"), "{console}");
    assert!(console.contains("agent-exit-1"), "{console}");
    assert!(report.active_branch.is_none(), "nothing was written");
    assert!(fx.store.snapshot().shadow_branches.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn bytes_that_are_not_a_frame_end_the_run() {
    let Some(fx) = fixture().await else { return };
    let report = run(&fx, "bad-frame.json", fx.token.clone()).await;
    let console = report.console.as_deref().expect("console");
    assert_eq!(report.return_code, Some(4), "{console}");
    assert!(console.contains("impossible length"), "{console}");
    assert!(!console.contains("still-2-running"), "{console}");
    assert_eq!(report.dispatched_count, 0);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    miri,
    ignore = "requires Cranelift JIT/Wasmtime unsupported under Miri"
)]
async fn the_guest_sets_its_clock_to_the_injected_one() {
    // 2040-01-01T00:00:00Z, which no host clock shows today.
    let clock = Arc::new(ManualClock::new(2_208_988_800_000));
    let Some(fx) = fixture_with(clock).await else {
        return;
    };
    let report = run(&fx, "clock.json", fx.token.clone()).await;
    let console = report.console.as_deref().expect("console");
    assert_eq!(report.outcome, Ok(()), "{console}");
    assert!(console.contains("agent-exit-0"), "{console}");
    assert!(console.contains("guest-year-2040"), "{console}");
}
