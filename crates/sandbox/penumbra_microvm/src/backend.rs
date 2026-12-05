//! The microVM tier as a [`SandboxBackend`] (ADR-0067).
//!
//! It is independent of the VMM: it resolves an [`ImageManifest`] to host paths, asks a
//! [`VmmFactory`] for a VM, and serves the guest ABI (ADR-0066) over `virtio-vsock` with a
//! [`GuestProxy`]. The capability token stays in the proxy, on the host.

use crate::vmm::{DiskSpec, Vm, VmConfig, VmExit, VmmError, VmmFactory, VsockListener};
use penumbra_core::core_types::StateDomain;
use penumbra_guest_abi::{FrameError, GuestProxy, McpGateway, read_frame, write_frame};
use penumbra_sandbox::{
    BoxFuture, ConsoleHandle, GuestArch, ImageFormat, ImageManifest, SandboxBackend, SandboxError,
    SandboxReport, SandboxSession, SandboxSpec, SandboxTier, TierAvailability,
};
use penumbra_store::StoreHandle;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The vsock port on which the host serves the guest ABI.
pub const GUEST_ABI_PORT: u32 = 1024;

const MIN_MEMORY_MIB: u32 = 64;
const POLL: Duration = Duration::from_millis(100);
const FORMATS: &[ImageFormat] = &[ImageFormat::DiskImage];

/// What this tier makes of a manifest: the VMM gets the kernel and disks as paths in the image
/// store, and the disks are read-only.
fn vm_config(manifest: &ImageManifest, root: &Path) -> Result<VmConfig, SandboxError> {
    let rejected = |reason: String| SandboxError::ImageRejected(reason);
    if let Some(arch) = manifest.arch {
        if GuestArch::host() != Some(arch) {
            return Err(rejected(format!(
                "the image is for {arch}, and a microVM runs only the host's architecture"
            )));
        }
    }
    if manifest.firmware.is_some() {
        return Err(rejected(
            "the microVM tier boots the kernel directly and takes no firmware".into(),
        ));
    }
    if manifest.console_script.is_some() {
        return Err(rejected(
            "the microVM tier cannot type a console script into the guest".into(),
        ));
    }
    if manifest.memory_mib < MIN_MEMORY_MIB {
        return Err(rejected(format!(
            "memory_mib must be at least {MIN_MEMORY_MIB} on the microVM tier"
        )));
    }
    let disk = |id: String, name: &str| DiskSpec {
        id,
        path: root.join(name),
        read_only: true,
    };
    Ok(VmConfig {
        vcpus: manifest.vcpus,
        memory_mib: manifest.memory_mib,
        kernel: root.join(&manifest.kernel),
        boot_args: manifest.boot_args.clone(),
        initrd: manifest.initrd.as_deref().map(|name| root.join(name)),
        root_disk: manifest
            .rootfs
            .as_deref()
            .map(|name| disk("rootfs".into(), name)),
        extra_disks: manifest
            .extra_disks
            .iter()
            .enumerate()
            .map(|(i, name)| disk(format!("disk{}", i + 1), name))
            .collect(),
        vsock: true,
    })
}

fn map_vmm(e: VmmError) -> SandboxError {
    match e {
        VmmError::Unavailable(reason) => SandboxError::TierUnavailable {
            tier: SandboxTier::HardwareMicroVm,
            reason,
        },
        VmmError::InvalidConfig(msg) => SandboxError::ImageRejected(msg),
        other => SandboxError::Backend(other.to_string()),
    }
}

/// The hardware-virtualized tier over any [`VmmFactory`].
pub struct MicroVmBackend<D: StateDomain> {
    factory: Arc<dyn VmmFactory>,
    store: StoreHandle<D>,
    images_root: PathBuf,
}

impl<D: StateDomain> MicroVmBackend<D> {
    /// `images_root` is the image store: the directory that manifests' file names refer to.
    #[must_use]
    pub fn new(factory: Arc<dyn VmmFactory>, store: StoreHandle<D>, images_root: PathBuf) -> Self {
        Self {
            factory,
            store,
            images_root,
        }
    }
}

impl<D: StateDomain> std::fmt::Debug for MicroVmBackend<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MicroVmBackend")
            .field("vmm", &self.factory.name())
            .field("images_root", &self.images_root)
            .finish_non_exhaustive()
    }
}

impl<D: StateDomain> SandboxBackend for MicroVmBackend<D> {
    fn tier(&self) -> SandboxTier {
        SandboxTier::HardwareMicroVm
    }

    fn availability(&self) -> TierAvailability {
        self.factory.availability()
    }

    fn supported_formats(&self) -> &'static [ImageFormat] {
        FORMATS
    }

    fn start(
        &self,
        spec: SandboxSpec,
    ) -> BoxFuture<'_, Result<Box<dyn SandboxSession>, SandboxError>> {
        Box::pin(async move {
            let SandboxSpec {
                image,
                agent_id,
                token,
                initial_branch,
                limits,
                entry: _,
                vfs: _,
                network,
            } = spec;
            if image.format != ImageFormat::DiskImage {
                return Err(SandboxError::UnsupportedImage {
                    tier: SandboxTier::HardwareMicroVm,
                    format: image.format,
                });
            }
            // Refused rather than ignored, so no caller believes something is attached.
            if network.is_some_and(|n| !n.allowed_hosts.is_empty()) {
                return Err(SandboxError::Backend(
                    "the microVM tier has no network egress yet".into(),
                ));
            }
            if let TierAvailability::Unavailable { reason } = self.factory.availability() {
                return Err(SandboxError::TierUnavailable {
                    tier: SandboxTier::HardwareMicroVm,
                    reason,
                });
            }
            let manifest = ImageManifest::parse(&image.bytes)?;
            let config = vm_config(&manifest, &self.images_root)?;

            let mut vm = self.factory.create(config).await.map_err(map_vmm)?;
            let listener = vm.listen_vsock(GUEST_ABI_PORT).map_err(map_vmm)?;
            let gateway = McpGateway::new(agent_id, token, initial_branch, self.store.clone());
            Ok(Box::new(MicroVmSession {
                vm,
                listener,
                proxy: GuestProxy::new(gateway),
                budget: Duration::from_millis(limits.cpu_budget),
            }) as Box<dyn SandboxSession>)
        })
    }
}

struct MicroVmSession<D: StateDomain> {
    vm: Box<dyn Vm>,
    listener: Box<dyn VsockListener>,
    proxy: GuestProxy<D>,
    /// Wall-clock budget. For this tier, `SandboxLimits::cpu_budget` is milliseconds.
    budget: Duration,
}

impl<D: StateDomain> std::fmt::Debug for MicroVmSession<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The proxy holds the token; never print it.
        f.debug_struct("MicroVmSession")
            .field("budget", &self.budget)
            .finish_non_exhaustive()
    }
}

/// Serves the guest ABI on the first connection until the guest hangs up or `stop` is set.
fn serve<D: StateDomain>(
    mut listener: Box<dyn VsockListener>,
    mut proxy: GuestProxy<D>,
    rt: &tokio::runtime::Handle,
    stop: &AtomicBool,
) -> GuestProxy<D> {
    let mut stream = loop {
        if stop.load(Ordering::Relaxed) {
            return proxy;
        }
        match listener.accept(POLL) {
            Ok(Some(stream)) => break stream,
            Ok(None) => {}
            Err(_) => return proxy,
        }
    };
    if stream.set_read_timeout(Some(POLL)).is_err() {
        return proxy;
    }
    while !stop.load(Ordering::Relaxed) {
        match read_frame(&mut stream) {
            Ok(Some(request)) => {
                let response = rt.block_on(proxy.handle(&request));
                if write_frame(&mut stream, &response).is_err() {
                    break;
                }
            }
            Err(e @ FrameError::Io(_)) if e.is_idle_timeout() => {}
            // The guest hung up, or sent something that is not a frame.
            Ok(None) | Err(_) => break,
        }
    }
    proxy
}

impl<D: StateDomain> SandboxSession for MicroVmSession<D> {
    fn tier(&self) -> SandboxTier {
        SandboxTier::HardwareMicroVm
    }

    fn console(&self) -> Option<ConsoleHandle> {
        Some(Arc::new(self.vm.console()))
    }

    fn run(self: Box<Self>) -> BoxFuture<'static, Result<SandboxReport, SandboxError>> {
        Box::pin(async move {
            let Self {
                mut vm,
                listener,
                proxy,
                budget,
            } = *self;
            let budget_ms = u64::try_from(budget.as_millis()).unwrap_or(u64::MAX);

            vm.start().await.map_err(map_vmm)?;
            let started = Instant::now();

            let stop = Arc::new(AtomicBool::new(false));
            let server = {
                let stop = stop.clone();
                let rt = tokio::runtime::Handle::current();
                tokio::task::spawn_blocking(move || serve(listener, proxy, &rt, &stop))
            };

            let waited = vm.wait_exit(budget).await;
            let (exit, timed_out) = match waited {
                Ok(Some(exit)) => (Ok(exit), false),
                Ok(None) => (vm.kill().await, true),
                Err(e) => {
                    let _ = vm.kill().await;
                    (Err(e), false)
                }
            };
            stop.store(true, Ordering::Relaxed);
            let proxy = server
                .await
                .map_err(|e| SandboxError::Backend(format!("serve task failed: {e}")))?;
            let consumed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

            if timed_out {
                return Err(SandboxError::OutOfCpuBudget { limit: budget_ms });
            }
            let exit = exit.map_err(map_vmm)?;
            let gateway = proxy.gateway();
            Ok(SandboxReport {
                tier: SandboxTier::HardwareMicroVm,
                outcome: match exit {
                    VmExit::Halted => Ok(()),
                    VmExit::Killed => Err("the VM was killed".into()),
                    VmExit::Failed(msg) => Err(msg),
                },
                return_code: None,
                cpu_budget: budget_ms,
                cpu_consumed: consumed,
                active_branch: gateway.active_branch(),
                dispatched_count: gateway.dispatched_count(),
                last_response_json: gateway
                    .last_outcome_json()
                    .and_then(|s| serde_json::from_str(s).ok()),
                console: None,
            })
        })
    }
}
