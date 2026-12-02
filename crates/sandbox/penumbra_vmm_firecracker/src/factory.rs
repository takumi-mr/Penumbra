use crate::vm::FirecrackerVm;
use penumbra_microvm::{ConsoleLog, DiskSpec, Vm, VmConfig, VmmError, VmmFactory};
use penumbra_sandbox::{BoxFuture, TierAvailability};
use serde_json::json;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const API_SOCKET_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_VCPUS: u8 = 32;
const MIN_MEMORY_MIB: u32 = 64;
/// The guest's context id on the vsock. Each VM has its own socket, so the id can repeat.
const GUEST_CID: u32 = 3;

static NEXT_VM: AtomicU64 = AtomicU64::new(0);

/// Where Firecracker is and where its per-VM files go.
#[derive(Debug, Clone)]
pub struct FirecrackerConfig {
    /// The `firecracker` executable.
    pub binary: PathBuf,
    /// A directory for per-VM sockets. Keep the path short: Unix socket paths are limited to
    /// about 100 bytes.
    pub work_root: PathBuf,
}

/// Creates Firecracker VMs.
#[derive(Debug, Clone)]
pub struct FirecrackerFactory {
    config: FirecrackerConfig,
}

impl FirecrackerFactory {
    #[must_use]
    pub fn new(config: FirecrackerConfig) -> Self {
        Self { config }
    }
}

fn invalid(msg: impl Into<String>) -> VmmError {
    VmmError::InvalidConfig(msg.into())
}

fn is_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file())
}

fn utf8(path: &Path) -> Result<&str, VmmError> {
    path.to_str()
        .ok_or_else(|| invalid(format!("{} is not valid UTF-8", path.display())))
}

/// Disk ids become part of an API path, so they are restricted to a safe alphabet.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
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
    if !is_file(&config.kernel) {
        return Err(invalid(format!(
            "kernel {} is not a file",
            config.kernel.display()
        )));
    }
    if config.root_disk.is_none() && config.initrd.is_none() {
        return Err(invalid("a VM needs a root disk, an initrd, or both"));
    }
    if let Some(initrd) = &config.initrd {
        if !is_file(initrd) {
            return Err(invalid(format!(
                "initrd {} is not a file",
                initrd.display()
            )));
        }
    }
    let mut ids: Vec<&str> = Vec::new();
    for disk in config.root_disk.iter().chain(&config.extra_disks) {
        if !valid_id(&disk.id) {
            return Err(invalid(format!("disk id '{}' is not allowed", disk.id)));
        }
        if ids.contains(&disk.id.as_str()) {
            return Err(invalid(format!("duplicate disk id '{}'", disk.id)));
        }
        ids.push(&disk.id);
        if !is_file(&disk.path) {
            return Err(invalid(format!(
                "disk {} is not a file",
                disk.path.display()
            )));
        }
    }
    Ok(())
}

/// Copies a child's output stream into a console log until it closes.
fn drain(mut source: impl Read + Send + 'static, log: ConsoleLog) {
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = source.read(&mut buf) {
            if n == 0 {
                break;
            }
            log.push(&buf[..n]);
        }
    });
}

fn drive_body(disk: &DiskSpec, root: bool) -> Result<serde_json::Value, VmmError> {
    Ok(json!({
        "drive_id": disk.id,
        "path_on_host": utf8(&disk.path)?,
        "is_root_device": root,
        "is_read_only": disk.read_only,
    }))
}

impl VmmFactory for FirecrackerFactory {
    fn name(&self) -> &'static str {
        "firecracker"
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
                reason: format!(
                    "cannot find the firecracker binary {}: {e}",
                    binary.display()
                ),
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
                .join(format!("fc-{}-{id}", std::process::id()));
            std::fs::create_dir_all(&dir).map_err(|e| VmmError::Launch(e.to_string()))?;
            let api_socket = dir.join("api.sock");
            let vsock_path = config.vsock.then(|| dir.join("vsock.sock"));

            // The VMM gets no environment: it needs nothing from the host's.
            let spawned = Command::new(&self.config.binary)
                .arg("--api-sock")
                .arg(&api_socket)
                .env_clear()
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn();
            let mut child = match spawned {
                Ok(child) => child,
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&dir);
                    return Err(VmmError::Launch(e.to_string()));
                }
            };
            let console = ConsoleLog::new();
            let vmm_log = ConsoleLog::new();
            if let Some(out) = child.stdout.take() {
                drain(out, console.clone());
            }
            if let Some(err) = child.stderr.take() {
                drain(err, vmm_log.clone());
            }
            // From here, dropping the VM kills the process and removes the directory.
            let vm =
                FirecrackerVm::new(child, dir, api_socket.clone(), vsock_path.clone(), console);

            let deadline = Instant::now() + API_SOCKET_TIMEOUT;
            while !api_socket.exists() {
                if Instant::now() >= deadline {
                    return Err(VmmError::Launch(format!(
                        "the API socket did not appear; the VMM said: {}",
                        vmm_log.snapshot()
                    )));
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }

            vm.configure(
                "PUT",
                "/machine-config".into(),
                json!({ "vcpu_count": config.vcpus, "mem_size_mib": config.memory_mib }),
            )
            .await?;
            let mut boot_source = json!({
                "kernel_image_path": utf8(&config.kernel)?,
                "boot_args": config.boot_args,
            });
            if let Some(initrd) = &config.initrd {
                boot_source["initrd_path"] = json!(utf8(initrd)?);
            }
            vm.configure("PUT", "/boot-source".into(), boot_source)
                .await?;
            if let Some(root) = &config.root_disk {
                vm.configure(
                    "PUT",
                    format!("/drives/{}", root.id),
                    drive_body(root, true)?,
                )
                .await?;
            }
            for disk in &config.extra_disks {
                vm.configure(
                    "PUT",
                    format!("/drives/{}", disk.id),
                    drive_body(disk, false)?,
                )
                .await?;
            }
            if let Some(path) = &vsock_path {
                vm.configure(
                    "PUT",
                    "/vsock".into(),
                    json!({ "guest_cid": GUEST_CID, "uds_path": utf8(path)? }),
                )
                .await?;
            }
            Ok(Box::new(vm) as Box<dyn Vm>)
        })
    }
}
