//! A real microVM edits the host's VFS through the guest agent (ADR-0068). Linux only.
//!
//! Needs `PENUMBRA_FIRECRACKER_DIR` (as in `firecracker.rs`) and `PENUMBRA_GUEST_AGENT`, the path
//! of the guest agent built for a static target:
//!
//! ```text
//! cargo build -p penumbra_guest_agent --target x86_64-unknown-linux-musl --release
//! ```
//!
//! Without them the tests pass as skipped. The guest has no root disk: it boots into an initramfs
//! made here, whose `/init` is the agent.

#![cfg(unix)]

use penumbra_capability::{
    CapabilityAuthority, CapabilityManifest, CapabilityToken, Caveat, SideEffectLevel,
};
use penumbra_core::runtime_model::BranchId;
use penumbra_hal::storage::HostDirectoryStorage;
use penumbra_microvm::MicroVmBackend;
use penumbra_sandbox::{
    ImageFormat, SandboxBackend, SandboxImage, SandboxLimits, SandboxReport, SandboxSpec,
};
use penumbra_store::{OsCoreStore, StoreConfig, StoreHandle};
use penumbra_vfs::{VfsAction, VfsContext, VfsDomain};
use penumbra_vmm_firecracker::{FirecrackerConfig, FirecrackerFactory};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Writes one entry of a `newc` cpio archive (what the kernel unpacks as an initramfs).
fn cpio_entry(out: &mut Vec<u8>, ino: u32, name: &str, mode: u32, rdev: (u32, u32), data: &[u8]) {
    let namesize = u32::try_from(name.len() + 1).expect("short name");
    let size = u32::try_from(data.len()).expect("small file");
    let fields = [
        ino, mode, 0, 0, 1, 0, size, 0, 0, rdev.0, rdev.1, namesize, 0,
    ];
    out.extend_from_slice(b"070701");
    for f in fields {
        out.extend_from_slice(format!("{f:08X}").as_bytes());
    }
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    out.resize(out.len().next_multiple_of(4), 0);
    out.extend_from_slice(data);
    out.resize(out.len().next_multiple_of(4), 0);
}

/// An initramfs holding `/init`, and `/dev/console` so that the guest's output reaches the serial
/// console.
fn initramfs(init: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    cpio_entry(&mut out, 1, "dev", 0o040_755, (0, 0), &[]);
    cpio_entry(&mut out, 2, "dev/console", 0o020_600, (5, 1), &[]);
    cpio_entry(&mut out, 3, "init", 0o100_755, (0, 0), init);
    cpio_entry(&mut out, 4, "TRAILER!!!", 0, (0, 0), &[]);
    out
}

struct ImageStore(PathBuf);

impl ImageStore {
    fn new(run_dir: &Path, init: &[u8]) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("penumbra-vfs-img-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&root).expect("create image store");
        let _ = std::fs::remove_file(root.join("vmlinux"));
        std::os::unix::fs::symlink(run_dir.join("vmlinux"), root.join("vmlinux")).expect("link");
        std::fs::write(root.join("initrd.cpio"), initramfs(init)).expect("write initramfs");
        Self(root)
    }
}

impl Drop for ImageStore {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn manifest(tool: &str) -> Vec<u8> {
    serde_json::json!({
        "kernel": "vmlinux",
        "initrd": "initrd.cpio",
        "boot_args": format!("console=ttyS0 reboot=k panic=1 pci=off -- {tool}"),
    })
    .to_string()
    .into_bytes()
}

struct Fixture {
    backend: Box<dyn SandboxBackend>,
    store: StoreHandle<VfsDomain>,
    token: CapabilityToken,
    _images: ImageStore,
}

async fn fixture(files: &[(&str, &str)]) -> Option<Fixture> {
    let (Some(dir), Some(agent)) = (
        std::env::var_os("PENUMBRA_FIRECRACKER_DIR").map(PathBuf::from),
        std::env::var_os("PENUMBRA_GUEST_AGENT").map(PathBuf::from),
    ) else {
        eprintln!("skipped: set PENUMBRA_FIRECRACKER_DIR and PENUMBRA_GUEST_AGENT");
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
    for (path, content) in files {
        store
            .dispatch_human(
                "human",
                VfsAction::WriteFile {
                    path: (*path).into(),
                    content: (*content).into(),
                    base_hash: None,
                },
            )
            .await
            .expect("seed");
    }
    let token = auth.approve_manifest(&CapabilityManifest {
        task_name: "VM edits files".into(),
        justification: "a tool in a microVM edits the VFS".into(),
        requested_subject: "vm-agent".into(),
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
        ttl_ms: 300_000,
        max_effect_budget: 100,
    });
    let init = std::fs::read(agent).expect("read the guest agent");
    let images = ImageStore::new(&dir, &init);
    let factory = Arc::new(FirecrackerFactory::new(FirecrackerConfig {
        binary: dir.join("firecracker"),
        work_root: std::env::temp_dir(),
    }));
    Some(Fixture {
        backend: Box::new(MicroVmBackend::new(
            factory,
            store.clone(),
            images.0.clone(),
        )),
        store,
        token,
        _images: images,
    })
}

async fn run(fx: &Fixture, tool: &str, token: CapabilityToken) -> SandboxReport {
    fx.backend
        .start(SandboxSpec {
            image: SandboxImage {
                format: ImageFormat::DiskImage,
                bytes: manifest(tool),
            },
            agent_id: "vm-agent".into(),
            token,
            initial_branch: None,
            limits: SandboxLimits { cpu_budget: 60_000 },
            entry: String::new(),
            vfs: Some(penumbra_sandbox::VfsHandle {
                mount_prefix: String::new(),
                read_only: false,
            }),
            network: None,
        })
        .await
        .expect("start")
        .run()
        .await
        .expect("run")
}

const NOTES: &str = "hello from the host\nsecond line\n";

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "spawns processes")]
async fn a_tool_in_a_real_microvm_edits_the_vfs_only_through_a_shadow_branch() {
    let Some(fx) = fixture(&[
        ("notes.txt", NOTES),
        ("docs/readme.txt", "docs\n"),
        ("scratch.tmp", "temporary\n"),
        ("data.bin.md", "keep as is\n"),
    ])
    .await
    else {
        return;
    };
    let report = run(&fx, "uppercase", fx.token.clone()).await;
    assert_eq!(report.outcome, Ok(()), "the guest finished cleanly");
    let branch: BranchId = report.active_branch.expect("the guest wrote to a branch");

    // Main is untouched until a human approves.
    let snap = fx.store.snapshot();
    assert_eq!(snap.main_state.content("notes.txt"), Some(NOTES));
    assert_eq!(snap.main_state.content("scratch.tmp"), Some("temporary\n"));
    assert_eq!(snap.main_state.content("INDEX.md"), None);

    // The branch holds what the tool did, computed from real files inside the VM.
    let draft = &snap
        .shadow_branches
        .get(&branch)
        .expect("branch")
        .draft_state;
    assert_eq!(
        draft.content("notes.txt"),
        Some("HELLO FROM THE HOST\nSECOND LINE\n")
    );
    assert_eq!(draft.content("docs/readme.txt"), Some("DOCS\n"));
    assert_eq!(draft.content("scratch.tmp"), None, "deleted by the tool");
    assert_eq!(draft.content("data.bin.md"), Some("keep as is\n"));
    let index = draft.content("INDEX.md").expect("a new file");
    assert_eq!(index, "data.bin.md\ndocs/readme.txt\nnotes.txt\n");

    // Approval commits the whole change atomically.
    fx.store
        .approve_branch("human", branch, None)
        .await
        .expect("approve");
    let main = &fx.store.snapshot().main_state;
    assert_eq!(
        main.content("notes.txt"),
        Some("HELLO FROM THE HOST\nSECOND LINE\n")
    );
    assert_eq!(main.content("scratch.tmp"), None);
    assert!(main.content("INDEX.md").is_some());
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "spawns processes")]
async fn a_tool_that_changes_nothing_sends_nothing() {
    let Some(fx) = fixture(&[("a.txt", "a\n"), ("b.txt", "b\n")]).await else {
        return;
    };
    let report = run(&fx, "noop", fx.token.clone()).await;
    assert_eq!(report.outcome, Ok(()));
    assert!(report.active_branch.is_none(), "no change, so no branch");
    // list_files plus one read per file: nothing was written back.
    assert_eq!(report.dispatched_count, 3);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "spawns processes")]
async fn a_read_only_token_lets_the_vm_read_but_every_change_is_refused() {
    let Some(fx) = fixture(&[("a.txt", "a\n")]).await else {
        return;
    };
    let read_only = fx
        .token
        .attenuate(Caveat::MaxSideEffect(SideEffectLevel::ReadOnly))
        .expect("attenuate");
    let report = run(&fx, "uppercase", read_only).await;
    // The agent exits when the host refuses its changes, so the guest crashes: a failure.
    assert!(report.outcome.is_err(), "{:?}", report.outcome);
    assert!(report.active_branch.is_none(), "nothing was written");
    assert_eq!(
        fx.store.snapshot().main_state.content("a.txt"),
        Some("a\n"),
        "Main is untouched"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "spawns processes")]
async fn tools_run_in_turn_on_binary_files_and_a_sync_reads_only_what_changed() {
    let Some(fx) = fixture(&[("notes.txt", NOTES)]).await else {
        return;
    };
    // `AAEC/w==` is the bytes 0, 1, 2, 255: not UTF-8.
    fx.store
        .dispatch_human(
            "human",
            VfsAction::WriteBinaryFile {
                path: "data.bin".into(),
                content_base64: "AAEC/w==".into(),
                base_hash: None,
            },
        )
        .await
        .expect("seed binary");
    let report = run(&fx, "binary noop", fx.token.clone()).await;
    assert_eq!(report.outcome, Ok(()), "the guest finished cleanly");
    // First sync: a listing and two reads. `binary`: two writes. Second sync: a listing and no
    // read, because the host has what the guest pushed. `noop`: nothing.
    assert_eq!(report.dispatched_count, 6);

    let branch: BranchId = report.active_branch.expect("a branch");
    let snap = fx.store.snapshot();
    let draft = &snap
        .shadow_branches
        .get(&branch)
        .expect("branch")
        .draft_state;
    assert_eq!(
        draft.content_bytes("data.bin"),
        Some(&[255_u8, 2, 1, 0][..])
    );
    let all: Vec<u8> = (0..=255).collect();
    assert_eq!(draft.content_bytes("bytes.bin"), Some(&all[..]));
    assert_eq!(draft.content("notes.txt"), Some(NOTES));
    assert_eq!(
        snap.main_state.content_bytes("data.bin"),
        Some(&[0_u8, 1, 2, 255][..])
    );
}
