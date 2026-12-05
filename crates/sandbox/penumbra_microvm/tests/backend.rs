//! `MicroVmBackend` over an in-memory fake VMM: no hypervisor needed (ADR-0067).
//! The fake's guests are threads. Uses tokio and threads, so not run under Miri.

use penumbra_capability::{
    CapabilityAuthority, CapabilityManifest, CapabilityToken, Caveat, SideEffectLevel,
};
use penumbra_demo::WorkspaceDomain;
use penumbra_guest_abi::{GuestSdk, StreamTransport};
use penumbra_microvm::{
    ConsoleLog, MicroVmBackend, Vm, VmConfig, VmExit, VmStream, VmmError, VmmFactory, VsockListener,
};
use penumbra_sandbox::{
    BoxFuture, ImageFormat, NetworkHandle, SandboxBackend, SandboxError, SandboxImage,
    SandboxLimits, SandboxSpec, SandboxTier, TierAvailability,
};
use penumbra_store::OsCoreStore;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

// ── An in-memory duplex stream ───────────────────────────────────────────────

#[derive(Debug)]
struct Pipe {
    tx: Sender<Vec<u8>>,
    rx: Receiver<Vec<u8>>,
    pending: Vec<u8>,
    timeout: Option<Duration>,
}

fn duplex() -> (Pipe, Pipe) {
    let (a_tx, b_rx) = channel();
    let (b_tx, a_rx) = channel();
    let end = |tx, rx| Pipe {
        tx,
        rx,
        pending: Vec::new(),
        timeout: None,
    };
    (end(a_tx, a_rx), end(b_tx, b_rx))
}

impl Read for Pipe {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pending.is_empty() {
            let chunk = match self.timeout {
                Some(t) => match self.rx.recv_timeout(t) {
                    Ok(c) => c,
                    Err(RecvTimeoutError::Timeout) => return Err(io::ErrorKind::TimedOut.into()),
                    Err(RecvTimeoutError::Disconnected) => return Ok(0),
                },
                None => match self.rx.recv() {
                    Ok(c) => c,
                    Err(_) => return Ok(0),
                },
            };
            self.pending = chunk;
        }
        let n = buf.len().min(self.pending.len());
        buf[..n].copy_from_slice(&self.pending[..n]);
        self.pending.drain(..n);
        Ok(n)
    }
}

impl Write for Pipe {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.tx
            .send(buf.to_vec())
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl VmStream for Pipe {
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> Result<(), VmmError> {
        self.timeout = timeout;
        Ok(())
    }
}

// ── The fake VMM ─────────────────────────────────────────────────────────────

type GuestFn = Arc<dyn Fn(Pipe, &AtomicBool) + Send + Sync>;

#[derive(Debug)]
struct FakeListener(Option<Receiver<Pipe>>);

impl VsockListener for FakeListener {
    fn accept(&mut self, timeout: Duration) -> Result<Option<Box<dyn VmStream>>, VmmError> {
        match self.0.as_ref().map(|rx| rx.recv_timeout(timeout)) {
            Some(Ok(pipe)) => Ok(Some(Box::new(pipe))),
            _ => Ok(None),
        }
    }
}

struct FakeVm {
    console: ConsoleLog,
    guest: GuestFn,
    to_host: Option<Sender<Pipe>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    exit: Arc<Mutex<Option<VmExit>>>,
    started: bool,
}

impl std::fmt::Debug for FakeVm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FakeVm")
    }
}

impl Vm for FakeVm {
    fn console(&self) -> ConsoleLog {
        self.console.clone()
    }
    fn listen_vsock(&mut self, _port: u32) -> Result<Box<dyn VsockListener>, VmmError> {
        let (tx, rx) = channel();
        self.to_host = Some(tx);
        Ok(Box::new(FakeListener(Some(rx))))
    }
    fn start(&mut self) -> BoxFuture<'_, Result<(), VmmError>> {
        Box::pin(async move {
            if self.started {
                return Err(VmmError::WrongState("started".into()));
            }
            self.started = true;
            self.console.push(b"fake guest booting");
            let (host_end, guest_end) = duplex();
            if let Some(tx) = &self.to_host {
                let _ = tx.send(host_end);
            }
            let guest = self.guest.clone();
            let stop = self.stop.clone();
            let exit = self.exit.clone();
            self.thread = Some(std::thread::spawn(move || {
                guest(guest_end, &stop);
                let mut e = exit.lock().expect("lock");
                if e.is_none() {
                    *e = Some(VmExit::Halted);
                }
            }));
            Ok(())
        })
    }
    fn wait_exit(&mut self, timeout: Duration) -> BoxFuture<'_, Result<Option<VmExit>, VmmError>> {
        Box::pin(async move {
            let deadline = std::time::Instant::now() + timeout;
            loop {
                if let Some(e) = self.exit.lock().expect("lock").clone() {
                    return Ok(Some(e));
                }
                if std::time::Instant::now() >= deadline {
                    return Ok(None);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
    }
    fn kill(&mut self) -> BoxFuture<'_, Result<VmExit, VmmError>> {
        Box::pin(async move {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
            let mut e = self.exit.lock().expect("lock");
            Ok(e.get_or_insert(VmExit::Killed).clone())
        })
    }
}

#[derive(Clone)]
struct FakeFactory {
    guest: GuestFn,
    available: bool,
    created: Arc<Mutex<Vec<VmConfig>>>,
}

impl std::fmt::Debug for FakeFactory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FakeFactory")
    }
}

impl VmmFactory for FakeFactory {
    fn name(&self) -> &'static str {
        "fake"
    }
    fn availability(&self) -> TierAvailability {
        if self.available {
            TierAvailability::Available
        } else {
            TierAvailability::Unavailable {
                reason: "fake VMM switched off".into(),
            }
        }
    }
    fn create(&self, config: VmConfig) -> BoxFuture<'_, Result<Box<dyn Vm>, VmmError>> {
        Box::pin(async move {
            self.created.lock().expect("lock").push(config);
            Ok(Box::new(FakeVm {
                console: ConsoleLog::new(),
                guest: self.guest.clone(),
                to_host: None,
                stop: Arc::new(AtomicBool::new(false)),
                thread: None,
                exit: Arc::new(Mutex::new(None)),
                started: false,
            }) as Box<dyn Vm>)
        })
    }
}

// ── Fixture ──────────────────────────────────────────────────────────────────

struct Fixture {
    backend: MicroVmBackend<WorkspaceDomain>,
    token: CapabilityToken,
    created: Arc<Mutex<Vec<VmConfig>>>,
}

fn fixture(available: bool, guest: GuestFn) -> Fixture {
    let auth = Arc::new(CapabilityAuthority::new_ephemeral(
        "kernel",
        penumbra_hal::env::system(),
    ));
    let (store, _task) = OsCoreStore::<WorkspaceDomain>::spawn(auth.clone(), 1, 128);
    let created = Arc::new(Mutex::new(Vec::new()));
    let factory = FakeFactory {
        guest,
        available,
        created: created.clone(),
    };
    let token = auth.approve_manifest(&CapabilityManifest {
        task_name: "fake VM test".into(),
        justification: "exercise the backend".into(),
        requested_subject: "vm-bot".into(),
        requested_actions: ["workspace.inspect_summary", "workspace.set_release_note"]
            .into_iter()
            .map(String::from)
            .collect(),
        resource_prefix: "/workspace".into(),
        max_side_effect: SideEffectLevel::Reversible,
        ttl_ms: 60_000,
        max_effect_budget: 10,
    });
    Fixture {
        backend: MicroVmBackend::new(Arc::new(factory), store, PathBuf::from("/images")),
        token,
        created,
    }
}

fn manifest(json: &serde_json::Value) -> Vec<u8> {
    json.to_string().into_bytes()
}

fn good_manifest() -> Vec<u8> {
    manifest(&serde_json::json!({
        "kernel": "vmlinux", "rootfs": "root.img", "extra_disks": ["data.img"], "boot_args": "x",
    }))
}

fn spec(bytes: Vec<u8>, token: CapabilityToken, budget_ms: u64) -> SandboxSpec {
    SandboxSpec {
        image: SandboxImage {
            format: ImageFormat::DiskImage,
            bytes,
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

/// A guest that calls the host through the SDK over its end of the stream.
fn sdk_guest() -> GuestFn {
    Arc::new(|pipe, _stop| {
        let mut sdk = GuestSdk::new(StreamTransport::new(pipe));
        let _ = sdk.dispatch_action("workspace.set_release_note", r#"{"note":"from a fake VM"}"#);
    })
}

fn sleeping_guest() -> GuestFn {
    Arc::new(|_pipe, stop| {
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(10));
        }
    })
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "uses threads")]
async fn a_guest_reaches_the_store_only_through_the_host_proxy() {
    let fx = fixture(true, sdk_guest());
    let session = fx
        .backend
        .start(spec(good_manifest(), fx.token.clone(), 30_000))
        .await
        .expect("start");
    assert_eq!(session.tier(), SandboxTier::HardwareMicroVm);
    let report = session.run().await.expect("run");
    assert_eq!(report.outcome, Ok(()));
    assert_eq!(report.dispatched_count, 1);
    assert!(report.active_branch.is_some());
    assert!(
        report
            .last_response_json
            .expect("outcome")
            .to_string()
            .contains("IsolatedInShadow")
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "uses threads")]
async fn the_token_is_enforced_for_a_guest_in_a_vm() {
    let fx = fixture(true, sdk_guest());
    let read_only = fx
        .token
        .attenuate(Caveat::MaxSideEffect(SideEffectLevel::ReadOnly))
        .expect("attenuate");
    let report = fx
        .backend
        .start(spec(good_manifest(), read_only, 30_000))
        .await
        .expect("start")
        .run()
        .await
        .expect("run");
    assert_eq!(report.dispatched_count, 1);
    assert!(report.active_branch.is_none());
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "uses threads")]
async fn the_manifest_becomes_a_read_only_config_inside_the_image_store() {
    let fx = fixture(true, sdk_guest());
    fx.backend
        .start(spec(good_manifest(), fx.token.clone(), 30_000))
        .await
        .expect("start")
        .run()
        .await
        .expect("run");
    let created = fx.created.lock().expect("lock");
    let config = &created[0];
    assert_eq!(config.kernel, PathBuf::from("/images/vmlinux"));
    let root = config.root_disk.as_ref().expect("a root disk");
    assert_eq!(root.path, PathBuf::from("/images/root.img"));
    assert!(root.read_only, "the guest's disks are read-only");
    assert!(config.initrd.is_none());
    assert_eq!(config.extra_disks.len(), 1);
    assert!(config.extra_disks[0].read_only);
    assert_ne!(config.extra_disks[0].id, root.id);
    assert!(config.vsock);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "uses threads")]
async fn a_guest_that_outlives_its_budget_is_killed() {
    let fx = fixture(true, sleeping_guest());
    let session = fx
        .backend
        .start(spec(good_manifest(), fx.token.clone(), 300))
        .await
        .expect("start");
    let console = session.console().expect("the microVM tier has a console");
    let err = session.run().await.expect_err("over budget");
    assert!(
        matches!(err, SandboxError::OutOfCpuBudget { limit: 300 }),
        "{err:?}"
    );
    assert_eq!(console.snapshot(), "fake guest booting");
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "uses threads")]
async fn bad_images_are_rejected_before_any_vm_exists() {
    let fx = fixture(true, sdk_guest());
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("not json", b"nope".to_vec()),
        (
            "unknown field",
            manifest(&serde_json::json!({
            "kernel": "k", "rootfs": "r", "boot_args": "", "init": "/bin/sh" })),
        ),
        (
            "traversal",
            manifest(&serde_json::json!({
            "kernel": "../k", "rootfs": "r", "boot_args": "" })),
        ),
        (
            "absolute",
            manifest(&serde_json::json!({
            "kernel": "/etc/k", "rootfs": "r", "boot_args": "" })),
        ),
        (
            "subdirectory",
            manifest(&serde_json::json!({
            "kernel": "k", "rootfs": "a/r", "boot_args": "" })),
        ),
        (
            "backslash",
            manifest(&serde_json::json!({
            "kernel": "k", "rootfs": "a\\r", "boot_args": "" })),
        ),
        (
            "bad disk name",
            manifest(&serde_json::json!({
            "kernel": "k", "rootfs": "r", "extra_disks": [".."], "boot_args": "" })),
        ),
        (
            "no cpus",
            manifest(&serde_json::json!({
            "kernel": "k", "rootfs": "r", "boot_args": "", "vcpus": 0 })),
        ),
        (
            "too many cpus",
            manifest(&serde_json::json!({
            "kernel": "k", "rootfs": "r", "boot_args": "", "vcpus": 200 })),
        ),
        (
            "too little memory for a microVM",
            manifest(&serde_json::json!({
            "kernel": "k", "rootfs": "r", "boot_args": "", "memory_mib": 32 })),
        ),
        (
            "another architecture",
            manifest(&serde_json::json!({
            "kernel": "k", "rootfs": "r", "boot_args": "",
            "arch": if cfg!(target_arch = "riscv64") { "x86_64" } else { "riscv64" } })),
        ),
        (
            "firmware",
            manifest(&serde_json::json!({
            "kernel": "k", "rootfs": "r", "boot_args": "", "firmware": "bbl" })),
        ),
        (
            "console script",
            manifest(&serde_json::json!({
            "kernel": "k", "rootfs": "r", "boot_args": "", "console_script": { "input": "ls" } })),
        ),
        (
            "tiny memory",
            manifest(&serde_json::json!({
            "kernel": "k", "rootfs": "r", "boot_args": "", "memory_mib": 1 })),
        ),
        (
            "huge memory",
            manifest(&serde_json::json!({
            "kernel": "k", "rootfs": "r", "boot_args": "", "memory_mib": 4_000_000 })),
        ),
    ];
    for (name, bytes) in cases {
        let err = fx
            .backend
            .start(spec(bytes, fx.token.clone(), 1000))
            .await
            .expect_err(name);
        assert!(
            matches!(err, SandboxError::ImageRejected(_)),
            "{name}: {err:?}"
        );
    }
    assert!(
        fx.created.lock().expect("lock").is_empty(),
        "no VM was created"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "uses threads")]
async fn other_image_formats_and_an_unavailable_vmm_are_refused() {
    let fx = fixture(true, sdk_guest());
    let mut wasm = spec(good_manifest(), fx.token.clone(), 1000);
    wasm.image.format = ImageFormat::WasmComponent;
    assert!(matches!(
        fx.backend.start(wasm).await.expect_err("format"),
        SandboxError::UnsupportedImage {
            tier: SandboxTier::HardwareMicroVm,
            ..
        }
    ));

    let off = fixture(false, sdk_guest());
    assert!(!off.backend.availability().is_available());
    assert!(matches!(
        off.backend
            .start(spec(good_manifest(), off.token.clone(), 1000))
            .await
            .expect_err("unavailable"),
        SandboxError::TierUnavailable { .. }
    ));
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(miri, ignore = "uses threads")]
async fn a_requested_network_is_refused_before_any_vm_exists() {
    let fx = fixture(true, sdk_guest());
    let mut with_hosts = spec(good_manifest(), fx.token.clone(), 1000);
    with_hosts.network = Some(NetworkHandle {
        allowed_hosts: vec!["example.com".into()],
        gateway_id: None,
    });
    let err = fx.backend.start(with_hosts).await.expect_err("network");
    assert!(matches!(err, SandboxError::Backend(_)), "{err:?}");
    assert!(
        fx.created.lock().expect("lock").is_empty(),
        "no VM was created"
    );

    // A handle that allows no host asks for no egress.
    let mut empty = spec(good_manifest(), fx.token.clone(), 1000);
    empty.network = Some(NetworkHandle::default());
    fx.backend.start(empty).await.expect("no egress asked for");
}
