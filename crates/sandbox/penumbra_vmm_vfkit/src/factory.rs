use crate::vm::VfkitVm;
use penumbra_microvm::{Vm, VmConfig, VmmError, VmmFactory};
use penumbra_sandbox::{BoxFuture, TierAvailability};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const MAX_VCPUS: u8 = 32;
const MIN_MEMORY_MIB: u32 = 64;

static NEXT_VM: AtomicU64 = AtomicU64::new(0);

/// Where vfkit is and where its per-VM files go.
#[derive(Debug, Clone)]
pub struct VfkitConfig {
    /// The `vfkit` executable, signed with the virtualization entitlement.
    pub binary: PathBuf,
    /// A directory for per-VM sockets and console logs. Keep the path short: Unix socket paths
    /// are limited to about 100 bytes.
    pub work_root: PathBuf,
}

/// Creates vfkit VMs.
#[derive(Debug, Clone)]
pub struct VfkitFactory {
    config: VfkitConfig,
}

impl VfkitFactory {
    #[must_use]
    pub fn new(config: VfkitConfig) -> Self {
        Self { config }
    }
}

fn invalid(msg: impl Into<String>) -> VmmError {
    VmmError::InvalidConfig(msg.into())
}

/// vfkit's options are comma-separated lists, with quotes around the kernel command line. A
/// value holding either could add options of its own, so it is refused.
pub(crate) fn option_value<'a>(what: &str, value: &'a str) -> Result<&'a str, VmmError> {
    if value.contains([',', '"', '\n']) {
        return Err(invalid(format!(
            "{what} must not contain a comma, a quote or a newline"
        )));
    }
    Ok(value)
}

pub(crate) fn path_value<'a>(what: &str, path: &'a Path) -> Result<&'a str, VmmError> {
    let text = path
        .to_str()
        .ok_or_else(|| invalid(format!("{} is not valid UTF-8", path.display())))?;
    option_value(what, text)
}

fn file<'a>(what: &str, path: &'a Path) -> Result<&'a str, VmmError> {
    if !std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
        return Err(invalid(format!("{what} {} is not a file", path.display())));
    }
    path_value(what, path)
}

fn validate(config: &VmConfig) -> Result<(), VmmError> {
    if config.vcpus == 0 || config.vcpus > MAX_VCPUS {
        return Err(invalid(format!("vcpus must be 1..={MAX_VCPUS}")));
    }
    if config.memory_mib < MIN_MEMORY_MIB {
        return Err(invalid(format!(
            "memory_mib must be at least {MIN_MEMORY_MIB}"
        )));
    }
    if config.root_disk.is_some() || !config.extra_disks.is_empty() {
        return Err(invalid(
            "the vfkit driver does not attach disks yet: use an initrd (ADR-0099)",
        ));
    }
    file("kernel", &config.kernel)?;
    let initrd = config
        .initrd
        .as_deref()
        .ok_or_else(|| invalid("a VM needs an initrd"))?;
    file("initrd", initrd)?;
    option_value("boot_args", &config.boot_args)?;
    Ok(())
}

impl VmmFactory for VfkitFactory {
    fn name(&self) -> &'static str {
        "vfkit"
    }

    fn availability(&self) -> TierAvailability {
        let binary = &self.config.binary;
        match std::fs::metadata(binary) {
            Ok(m) if m.is_file() && m.permissions().mode() & 0o111 != 0 => {
                TierAvailability::Available
            }
            Ok(_) => TierAvailability::Unavailable {
                reason: format!("{} is not an executable file", binary.display()),
            },
            Err(e) => TierAvailability::Unavailable {
                reason: format!("cannot find the vfkit binary {}: {e}", binary.display()),
            },
        }
    }

    fn create(&self, config: VmConfig) -> BoxFuture<'_, Result<Box<dyn Vm>, VmmError>> {
        Box::pin(async move {
            validate(&config)?;
            if let TierAvailability::Unavailable { reason } = self.availability() {
                return Err(VmmError::Unavailable(reason));
            }
            let id = NEXT_VM.fetch_add(1, Ordering::Relaxed);
            let dir = self
                .config
                .work_root
                .join(format!("vk-{}-{id}", std::process::id()));
            path_value("work directory", &dir)?;
            std::fs::create_dir_all(&dir).map_err(|e| VmmError::Launch(e.to_string()))?;
            // vfkit takes every device on its command line, so the process starts with the VM.
            Ok(Box::new(VfkitVm::new(self.config.binary.clone(), config, dir)) as Box<dyn Vm>)
        })
    }
}
