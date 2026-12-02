//! `MicroVmBackend` over real Firecracker guests, with a real store (ADR-0067). Linux only.
//!
//! Needs `PENUMBRA_FIRECRACKER_DIR`, as in `firecracker.rs`; without it the tests pass as skipped.

#![cfg(unix)]

use penumbra_capability::{
    CapabilityAuthority, CapabilityManifest, CapabilityToken, Caveat, SideEffectLevel,
};
use penumbra_demo::WorkspaceDomain;
use penumbra_guest_abi::wire::{Request, encode_request};
use penumbra_microvm::MicroVmBackend;
use penumbra_sandbox::{
    ImageFormat, SandboxBackend, SandboxError, SandboxImage, SandboxLimits, SandboxSpec,
    SandboxTier,
};
use penumbra_store::OsCoreStore;
use penumbra_vmm_firecracker::{FirecrackerConfig, FirecrackerFactory};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

const ENV: &str = "PENUMBRA_FIRECRACKER_DIR";

/// An image store with the kernel and root disk linked in, and one data disk holding the request
/// the guest will send. Removed on drop.
struct ImageStore(PathBuf);

impl ImageStore {
    fn new(run_dir: &Path, request: &[u8]) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("penumbra-img-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&root).expect("create image store");
        for name in ["vmlinux", "rootfs.squashfs"] {
            let _ = std::fs::remove_file(root.join(name));
            std::os::unix::fs::symlink(run_dir.join(name), root.join(name)).expect("link");
        }
        // A raw disk: a u32 length, then the request message.
        let mut disk = u32::try_from(request.len())
            .expect("small request")
            .to_le_bytes()
            .to_vec();
        disk.extend_from_slice(request);
        // A block device is a whole number of 512-byte sectors; a shorter file reads as empty.
        disk.resize(disk.len().next_multiple_of(512), 0);
        std::fs::write(root.join("request.bin"), disk).expect("write data disk");
        Self(root)
    }
}

impl Drop for ImageStore {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Python for the guest's init: send the request from `/dev/vdb` to the host over vsock port 1024
/// as one frame, print the reply as hex, and shut down.
const GUEST_ABI_CLIENT: &str = "import os,ctypes,socket,struct;\
    d=open('/dev/vdb','rb').read(65536);n=struct.unpack('<I',d[:4])[0];q=d[4:4+n];\
    s=socket.socket(socket.AF_VSOCK,socket.SOCK_STREAM);s.connect((2,1024));\
    s.sendall(struct.pack('<I',len(q))+q);\
    f=s.makefile('rb');l=struct.unpack('<I',f.read(4))[0];r=f.read(l);\
    print('REPLY:'+r.hex(),flush=True);os.sync();ctypes.CDLL(None).reboot(0x1234567)";

fn manifest_json(guest_code: &str) -> Vec<u8> {
    serde_json::json!({
        "kernel": "vmlinux",
        "rootfs": "rootfs.squashfs",
        "extra_disks": ["request.bin"],
        "boot_args": format!(
            "console=ttyS0 reboot=k panic=1 pci=off root=/dev/vda ro \
             init=/usr/bin/python3 -- -c \"{guest_code}\""
        ),
    })
    .to_string()
    .into_bytes()
}

fn permissions() -> CapabilityManifest {
    CapabilityManifest {
        task_name: "microVM test".into(),
        justification: "A guest in a VM calls the host".into(),
        requested_subject: "vm-bot".into(),
        requested_actions: ["workspace.inspect_summary", "workspace.set_release_note"]
            .into_iter()
            .map(String::from)
            .collect(),
        resource_prefix: "/workspace".into(),
        max_side_effect: SideEffectLevel::Reversible,
        ttl_ms: 120_000,
        max_effect_budget: 10,
    }
}

struct Fixture {
    backend: Box<dyn SandboxBackend>,
    token: CapabilityToken,
    _images: ImageStore,
}

fn fixture() -> Option<Fixture> {
    let Some(dir) = std::env::var_os(ENV).map(PathBuf::from) else {
        eprintln!("skipped: set {ENV} to run the Firecracker tests");
        return None;
    };
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let (store, _task) = OsCoreStore::<WorkspaceDomain>::spawn(auth.clone(), 1, 128);
    let request = encode_request(
        1,
        &Request::DispatchAction {
            tool: "workspace.set_release_note".into(),
            args_json: r#"{"note":"written from inside a microVM"}"#.into(),
        },
    );
    let images = ImageStore::new(&dir, &request);
    let factory = Arc::new(FirecrackerFactory::new(FirecrackerConfig {
        binary: dir.join("firecracker"),
        work_root: std::env::temp_dir(),
    }));
    Some(Fixture {
        backend: Box::new(MicroVmBackend::new(factory, store, images.0.clone())),
        token: auth.approve_manifest(&permissions()),
        _images: images,
    })
}

fn spec(manifest: Vec<u8>, token: CapabilityToken, budget_ms: u64) -> SandboxSpec {
    SandboxSpec {
        image: SandboxImage {
            format: ImageFormat::DiskImage,
            bytes: manifest,
        },
        agent_id: "vm-bot".into(),
        token,
        initial_branch: None,
        limits: SandboxLimits {
            cpu_budget: budget_ms,
        },
        entry: String::new(),
        vfs: None,
        network: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "spawns processes")]
async fn a_guest_in_a_real_microvm_changes_state_only_through_the_host() {
    let Some(fx) = fixture() else { return };
    let session = fx
        .backend
        .start(spec(
            manifest_json(GUEST_ABI_CLIENT),
            fx.token.clone(),
            60_000,
        ))
        .await
        .expect("start");
    assert_eq!(session.tier(), SandboxTier::HardwareMicroVm);
    let report = session.run().await.expect("run");

    assert_eq!(report.tier, SandboxTier::HardwareMicroVm);
    assert_eq!(report.outcome, Ok(()), "the guest halted cleanly");
    assert_eq!(report.dispatched_count, 1);
    assert!(
        report.active_branch.is_some(),
        "the write is isolated in a ShadowBranch, not applied to Main"
    );
    let outcome = report.last_response_json.expect("outcome").to_string();
    assert!(outcome.contains("IsolatedInShadow"), "{outcome}");
    assert!(report.cpu_consumed < report.cpu_budget);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "spawns processes")]
async fn a_narrowed_token_is_enforced_for_a_guest_in_a_vm() {
    let Some(fx) = fixture() else { return };
    let read_only = fx
        .token
        .attenuate(Caveat::MaxSideEffect(SideEffectLevel::ReadOnly))
        .expect("attenuate");
    let report = fx
        .backend
        .start(spec(manifest_json(GUEST_ABI_CLIENT), read_only, 60_000))
        .await
        .expect("start")
        .run()
        .await
        .expect("run");
    assert_eq!(report.dispatched_count, 1, "the call reached the host");
    assert!(report.active_branch.is_none(), "but nothing was written");
    assert!(report.last_response_json.is_none());
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "spawns processes")]
async fn a_guest_that_outlives_its_budget_is_killed() {
    let Some(fx) = fixture() else { return };
    let started = std::time::Instant::now();
    let err = fx
        .backend
        .start(spec(
            manifest_json("import time;time.sleep(600)"),
            fx.token.clone(),
            1_500,
        ))
        .await
        .expect("start")
        .run()
        .await
        .expect_err("over budget");
    assert!(
        matches!(err, SandboxError::OutOfCpuBudget { limit: 1_500 }),
        "{err:?}"
    );
    assert!(
        started.elapsed().as_secs() < 30,
        "the VM was stopped, not waited out"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "spawns processes")]
async fn manifests_cannot_reach_outside_the_image_store() {
    let Some(fx) = fixture() else { return };
    for bad in ["../etc/passwd", "/etc/passwd", "a/b", ".."] {
        let manifest = serde_json::json!({
            "kernel": bad, "rootfs": "rootfs.squashfs", "boot_args": "x",
        })
        .to_string()
        .into_bytes();
        let err = fx
            .backend
            .start(spec(manifest, fx.token.clone(), 1_000))
            .await
            .expect_err("rejected");
        assert!(
            matches!(err, SandboxError::ImageRejected(_)),
            "{bad}: {err:?}"
        );
    }
}
