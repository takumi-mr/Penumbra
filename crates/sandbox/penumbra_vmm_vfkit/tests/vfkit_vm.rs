//! A real vfkit VM edits the host's VFS through the guest agent (ADR-0099). macOS only.
//!
//! Needs `PENUMBRA_VFKIT_DIR`, holding `vfkit` and `vmlinux` (the guest `bzImage`), and
//! `PENUMBRA_GUEST_AGENT`, the guest agent built for `x86_64-unknown-linux-musl`. Without them
//! the tests pass as skipped.

#![cfg(unix)]

use penumbra_capability::{
    CapabilityAuthority, CapabilityManifest, CapabilityToken, Caveat, SideEffectLevel,
};
use penumbra_hal::storage::HostDirectoryStorage;
use penumbra_microvm::MicroVmBackend;
use penumbra_microvm::initramfs::initramfs;
use penumbra_sandbox::{
    ImageFormat, SandboxBackend, SandboxError, SandboxImage, SandboxLimits, SandboxReport,
    SandboxSpec,
};
use penumbra_store::{OsCoreStore, StoreConfig, StoreHandle};
use penumbra_vfs::{VfsAction, VfsContext, VfsDomain};
use penumbra_vmm_vfkit::{VfkitConfig, VfkitFactory};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

struct ImageStore(PathBuf);

impl ImageStore {
    fn new(run_dir: &Path, init: &[u8]) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("pvk-img-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&root).expect("create image store");
        let _ = std::fs::remove_file(root.join("vmlinux"));
        std::os::unix::fs::symlink(run_dir.join("vmlinux"), root.join("vmlinux")).expect("link");
        std::fs::write(
            root.join("initrd.cpio"),
            initramfs(init).expect("a small agent"),
        )
        .expect("write initramfs");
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
        "boot_args": format!("console=hvc0 panic=1 -- --poweroff {tool}"),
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
        std::env::var_os("PENUMBRA_VFKIT_DIR").map(PathBuf::from),
        std::env::var_os("PENUMBRA_GUEST_AGENT").map(PathBuf::from),
    ) else {
        eprintln!("skipped: set PENUMBRA_VFKIT_DIR and PENUMBRA_GUEST_AGENT");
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
    let factory = Arc::new(VfkitFactory::new(VfkitConfig {
        binary: dir.join("vfkit"),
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

async fn run(
    fx: &Fixture,
    tool: &str,
    token: CapabilityToken,
    budget_ms: u64,
) -> Result<SandboxReport, SandboxError> {
    let session = fx
        .backend
        .start(SandboxSpec {
            image: SandboxImage {
                format: ImageFormat::DiskImage,
                bytes: manifest(tool),
            },
            agent_id: "vm-agent".into(),
            token,
            initial_branch: None,
            limits: SandboxLimits {
                cpu_budget: budget_ms,
            },
            entry: String::new(),
            vfs: Some(penumbra_sandbox::VfsHandle {
                mount_prefix: String::new(),
                read_only: false,
            }),
            network: None,
        })
        .await
        .expect("start");
    let console = session.console().expect("a console");
    let result = session.run().await;
    eprintln!(
        "--- guest console ({tool})
{}",
        console.snapshot()
    );
    result
}

const NOTES: &str = "hello from the host
second line
";

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "spawns processes")]
async fn a_tool_in_a_vfkit_vm_edits_the_vfs_only_through_a_shadow_branch() {
    let Some(fx) = fixture(&[
        ("notes.txt", NOTES),
        (
            "scratch.tmp",
            "temporary
",
        ),
    ])
    .await
    else {
        return;
    };
    let report = run(&fx, "uppercase", fx.token.clone(), 60_000)
        .await
        .expect("run");
    assert_eq!(report.outcome, Ok(()), "the guest powered off");
    let branch = report.active_branch.expect("the guest wrote to a branch");
    let snap = fx.store.snapshot();
    assert_eq!(snap.main_state.content("notes.txt"), Some(NOTES));
    let draft = &snap
        .shadow_branches
        .get(&branch)
        .expect("branch")
        .draft_state;
    assert_eq!(
        draft.content("notes.txt"),
        Some(
            "HELLO FROM THE HOST
SECOND LINE
"
        )
    );
    assert_eq!(draft.content("scratch.tmp"), None, "deleted by the tool");
    fx.store
        .approve_branch("human", branch, None)
        .await
        .expect("approve");
    assert_eq!(fx.store.snapshot().main_state.content("scratch.tmp"), None);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "spawns processes")]
async fn a_read_only_token_makes_the_guest_fail_and_changes_nothing() {
    let Some(fx) = fixture(&[(
        "a.txt", "a
",
    )])
    .await
    else {
        return;
    };
    let read_only = fx
        .token
        .attenuate(Caveat::MaxSideEffect(SideEffectLevel::ReadOnly))
        .expect("attenuate");
    let report = run(&fx, "uppercase", read_only, 60_000).await.expect("run");
    // The agent exits as init, so the guest panics: the driver must notice and stop the VM.
    assert_eq!(report.outcome, Err("the guest kernel panicked".to_string()));
    assert!(report.active_branch.is_none());
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "spawns processes")]
async fn a_guest_that_outlives_its_budget_is_killed() {
    let Some(fx) = fixture(&[(
        "a.txt", "a
",
    )])
    .await
    else {
        return;
    };
    let result = run(&fx, "noop", fx.token.clone(), 50).await;
    assert!(
        matches!(result, Err(SandboxError::OutOfCpuBudget { limit: 50 })),
        "{result:?}"
    );
}
