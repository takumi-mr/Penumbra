//! Hardware-virtualization probe (ADR-0060 / ADR-0065).
//!
//! Decides whether the microVM sandbox tier can exist on this machine, and hands the opened
//! device to the host as a capability. Probing must run **before** the syscall lockdown
//! (ADR-0040), because opening `/dev/kvm` is forbidden afterwards, as DRM and input are
//! (ADR-0043).
//!
//! - Linux: `/dev/kvm` is opened read-write and checked to be the KVM character device
//!   (major 10, minor 232). A regular file or another device at that path is not accepted.
//! - macOS: `sysctl kern.hv_support` says whether Hypervisor.framework can be used (ADR-0097).
//! - Windows: the install state of the virtualization features is read from the OS management
//!   information (ADR-0097). Only the Windows Hypervisor Platform (WHP) counts as available;
//!   the Virtual Machine Platform (WSL2) and Hyper-V are reported in the details.
//!
//! The macOS and Windows probes only detect: they ask a system tool instead of calling the
//! platform APIs, which are FFI and need `unsafe` (ADR-0013). They carry no device, and no
//! microVM backend uses them yet.
//!
//! The KVM API version is not queried: that needs an `ioctl`, which is `unsafe` in `rustix`
//! and would add a dependency elsewhere. The VMM that drives the device checks it.

#[cfg(target_os = "linux")]
use std::os::fd::OwnedFd;
#[cfg(target_os = "linux")]
use std::path::Path;

/// The hypervisor interface of the host OS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HypervisorKind {
    /// Linux KVM (`/dev/kvm`).
    Kvm,
    /// macOS Hypervisor.framework.
    Hvf,
    /// Windows Hypervisor Platform.
    Whp,
}

impl std::fmt::Display for HypervisorKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Kvm => "kvm",
            Self::Hvf => "hvf",
            Self::Whp => "whp",
        })
    }
}

/// Whether hardware virtualization can be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HypervisorStatus {
    Available(HypervisorKind),
    /// Not usable, with a reason a person can act on.
    Unavailable {
        reason: String,
    },
}

impl HypervisorStatus {
    #[must_use]
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Available(_))
    }
}

/// The opened hypervisor device, held by the host. Possession of it is the capability to
/// create virtual machines; it is never put into guest memory.
#[derive(Debug)]
pub struct HypervisorDevice {
    kind: HypervisorKind,
    #[cfg(target_os = "linux")]
    fd: OwnedFd,
}

impl HypervisorDevice {
    #[must_use]
    pub fn kind(&self) -> HypervisorKind {
        self.kind
    }

    /// Takes the device file descriptor, for a launcher that starts the VMM with it.
    #[cfg(target_os = "linux")]
    #[must_use]
    pub fn into_fd(self) -> OwnedFd {
        self.fd
    }
}

/// The outcome of a probe.
#[derive(Debug)]
pub struct HypervisorProbe {
    pub status: HypervisorStatus,
    /// The opened device. Only an available Linux KVM probe has one: Hypervisor.framework and
    /// WHP have no device to hold.
    pub device: Option<HypervisorDevice>,
    /// Other virtualization interfaces seen on this host, one line each, for the log.
    pub details: Vec<String>,
}

impl HypervisorProbe {
    fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            status: HypervisorStatus::Unavailable {
                reason: reason.into(),
            },
            device: None,
            details: Vec::new(),
        }
    }

    fn detected(kind: HypervisorKind) -> Self {
        Self {
            status: HypervisorStatus::Available(kind),
            device: None,
            details: Vec::new(),
        }
    }
}

/// Probes the host's hypervisor. Run it before applying the lockdown.
#[cfg(target_os = "linux")]
#[must_use]
pub fn probe() -> HypervisorProbe {
    probe_kvm_at(Path::new("/dev/kvm"))
}

#[cfg(target_os = "macos")]
#[must_use]
pub fn probe() -> HypervisorProbe {
    let output = run_probe_tool(
        std::path::Path::new("/usr/sbin/sysctl"),
        &["-n", "kern.hv_support"],
    );
    match output {
        Ok(out) => probe_from_hv_support(&out),
        Err(e) => HypervisorProbe::unavailable(format!("cannot read kern.hv_support: {e}")),
    }
}

#[cfg(windows)]
#[must_use]
pub fn probe() -> HypervisorProbe {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let powershell =
        std::path::PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    // Reading the feature state needs no administrator rights.
    let query = format!(
        "Get-CimInstance Win32_OptionalFeature -Filter \"Name='{WHP_FEATURE}' OR \
         Name='{VMP_FEATURE}' OR Name='{HYPERV_FEATURE}'\" | \
         ForEach-Object {{ '{{0}}={{1}}' -f $_.Name, $_.InstallState }}"
    );
    let args = ["-NoProfile", "-NonInteractive", "-Command", query.as_str()];
    match run_probe_tool(&powershell, &args) {
        Ok(out) => probe_from_windows_features(&out),
        Err(e) => HypervisorProbe::unavailable(format!(
            "cannot read the Windows features (a low-integrity process may not read them): {e}"
        )),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
#[must_use]
pub fn probe() -> HypervisorProbe {
    HypervisorProbe::unavailable(
        "hardware virtualization probing is implemented for Linux, macOS and Windows only",
    )
}

/// Longest time a system tool may take to answer a probe.
#[cfg(any(target_os = "macos", windows))]
const PROBE_TOOL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Runs a system tool by absolute path and returns its standard output. The output of the
/// probes is a few lines, so it fits in the pipe while waiting.
#[cfg(any(target_os = "macos", windows))]
fn run_probe_tool(program: &std::path::Path, args: &[&str]) -> Result<String, String> {
    use std::io::Read as _;
    use std::process::{Command, Stdio};

    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{}: {e}", program.display()))?;
    let deadline = std::time::Instant::now() + PROBE_TOOL_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{} did not answer in time", program.display()));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    if !status.success() {
        return Err(format!("{} failed: {status}", program.display()));
    }
    let mut out = Vec::new();
    child
        .stdout
        .take()
        .ok_or_else(|| "no output pipe".to_string())?
        .read_to_end(&mut out)
        .map_err(|e| e.to_string())?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// Interprets the output of `sysctl -n kern.hv_support` (macOS).
#[must_use]
pub fn probe_from_hv_support(output: &str) -> HypervisorProbe {
    match output.trim() {
        "1" => HypervisorProbe::detected(HypervisorKind::Hvf),
        "0" => HypervisorProbe::unavailable(
            "this Mac does not support Hypervisor.framework (kern.hv_support is 0)",
        ),
        other => {
            HypervisorProbe::unavailable(format!("unexpected value of kern.hv_support: '{other}'"))
        }
    }
}

const WHP_FEATURE: &str = "HypervisorPlatform";
const VMP_FEATURE: &str = "VirtualMachinePlatform";
const HYPERV_FEATURE: &str = "Microsoft-Hyper-V-Hypervisor";

/// Interprets lines of `<feature name>=<InstallState>` from `Win32_OptionalFeature`
/// (1 is enabled, 2 disabled, 3 absent).
#[must_use]
pub fn probe_from_windows_features(output: &str) -> HypervisorProbe {
    let state = |feature: &str| {
        output.lines().find_map(|line| {
            let (name, value) = line.trim().split_once('=')?;
            (name == feature).then(|| match value.trim() {
                "1" => "enabled",
                "2" => "disabled",
                "3" => "absent",
                _ => "unknown",
            })
        })
    };
    let whp = state(WHP_FEATURE).unwrap_or("unknown");
    let vmp = state(VMP_FEATURE).unwrap_or("unknown");
    let hyperv = state(HYPERV_FEATURE).unwrap_or("unknown");
    let mut probe = if whp == "enabled" {
        HypervisorProbe::detected(HypervisorKind::Whp)
    } else {
        let mut reason = format!("the Windows Hypervisor Platform feature is {whp}");
        if vmp == "enabled" {
            reason.push_str(
                "; the Virtual Machine Platform is enabled, so penumbrad run inside WSL2 \
                 can use KVM if /dev/kvm exists there",
            );
        }
        HypervisorProbe::unavailable(reason)
    };
    probe.details = vec![
        format!("Windows Hypervisor Platform: {whp}"),
        format!("Virtual Machine Platform (WSL2): {vmp}"),
        format!("Hyper-V: {hyperv}"),
    ];
    probe
}

/// Probes the KVM device at `path` (a parameter so that tests can point elsewhere).
#[cfg(target_os = "linux")]
#[must_use]
pub fn probe_kvm_at(path: &Path) -> HypervisorProbe {
    use rustix::fs::{Mode, OFlags, fstat, major, minor, open};
    use rustix::io::Errno;

    const KVM_MAJOR: u32 = 10;
    const KVM_MINOR: u32 = 232;

    let fd = match open(path, OFlags::RDWR | OFlags::CLOEXEC, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => {
            return HypervisorProbe::unavailable(format!(
                "{} does not exist: the kvm module is not loaded, or virtualization is \
                 disabled in firmware",
                path.display()
            ));
        }
        Err(Errno::ACCESS | Errno::PERM) => {
            return HypervisorProbe::unavailable(format!(
                "permission denied opening {}: the user must be allowed to use KVM \
                 (for example by group membership)",
                path.display()
            ));
        }
        Err(e) => {
            return HypervisorProbe::unavailable(format!("cannot open {}: {e}", path.display()));
        }
    };
    let is_kvm = fstat(&fd).is_ok_and(|st| {
        st.st_mode & 0o170_000 == 0o020_000
            && major(st.st_rdev) == KVM_MAJOR
            && minor(st.st_rdev) == KVM_MINOR
    });
    if !is_kvm {
        return HypervisorProbe::unavailable(format!(
            "{} is not the KVM character device (10:232)",
            path.display()
        ));
    }
    HypervisorProbe {
        status: HypervisorStatus::Available(HypervisorKind::Kvm),
        device: Some(HypervisorDevice {
            kind: HypervisorKind::Kvm,
            fd,
        }),
        details: Vec::new(),
    }
}
