//! Hardware-virtualization probe (ADR-0060 / ADR-0065).
//!
//! Decides whether the microVM sandbox tier can exist on this machine, and hands the opened
//! device to the host as a capability. Probing must run **before** the syscall lockdown
//! (ADR-0040), because opening `/dev/kvm` is forbidden afterwards, as DRM and input are
//! (ADR-0043).
//!
//! - Linux: `/dev/kvm` is opened read-write and checked to be the KVM character device
//!   (major 10, minor 232). A regular file or another device at that path is not accepted.
//! - macOS (Hypervisor.framework) and Windows (WHP) are reported as unavailable with a reason.
//!   Their APIs are FFI, which needs `unsafe` (ADR-0013), so no probe is implemented there yet.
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

/// The outcome of a probe: the status, and the device when it is available.
#[derive(Debug)]
pub struct HypervisorProbe {
    pub status: HypervisorStatus,
    pub device: Option<HypervisorDevice>,
}

impl HypervisorProbe {
    fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            status: HypervisorStatus::Unavailable {
                reason: reason.into(),
            },
            device: None,
        }
    }
}

/// Probes the host's hypervisor. Run it before applying the lockdown.
#[cfg(target_os = "linux")]
#[must_use]
pub fn probe() -> HypervisorProbe {
    probe_kvm_at(Path::new("/dev/kvm"))
}

#[cfg(not(target_os = "linux"))]
#[must_use]
pub fn probe() -> HypervisorProbe {
    HypervisorProbe::unavailable(
        "hardware virtualization probing is only implemented for Linux KVM; \
         Hypervisor.framework and WHP need FFI, which is not allowed (ADR-0013)",
    )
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
    }
}
