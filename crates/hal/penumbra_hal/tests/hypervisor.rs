//! Hardware-virtualization probe (ADR-0065 / ADR-0097).

use penumbra_hal::hypervisor::{
    HypervisorKind, HypervisorStatus, probe, probe_from_hv_support, probe_from_windows_features,
};

#[test]
#[cfg_attr(miri, ignore = "opens devices or runs system tools")]
fn probe_reports_a_status_consistent_with_its_device() {
    let p = probe();
    println!("{:?} {:?}", p.status, p.details);
    match &p.status {
        HypervisorStatus::Available(kind) => {
            // Only KVM has a device to hold.
            assert_eq!(p.device.is_some(), *kind == HypervisorKind::Kvm);
            if let Some(device) = &p.device {
                assert_eq!(device.kind(), *kind);
            }
        }
        HypervisorStatus::Unavailable { reason } => {
            assert!(p.device.is_none());
            assert!(!reason.is_empty(), "an unavailable status explains why");
        }
    }
}

fn unavailable_reason(status: &HypervisorStatus) -> &str {
    match status {
        HypervisorStatus::Unavailable { reason } => reason,
        HypervisorStatus::Available(kind) => panic!("unexpectedly available: {kind}"),
    }
}

#[test]
fn macos_hv_support_is_read_strictly() {
    let yes = probe_from_hv_support("1\n");
    assert_eq!(yes.status, HypervisorStatus::Available(HypervisorKind::Hvf));
    assert!(yes.device.is_none());
    let no = probe_from_hv_support("0\n");
    assert!(unavailable_reason(&no.status).contains("does not support"));
    for odd in ["", "2", "yes", "1 1"] {
        let p = probe_from_hv_support(odd);
        assert!(
            unavailable_reason(&p.status).contains("unexpected"),
            "{odd}"
        );
    }
}

#[test]
fn windows_counts_only_the_hypervisor_platform_as_available() {
    // A WSL2 host without the Hypervisor Platform feature.
    let wsl = probe_from_windows_features(
        "HypervisorPlatform=2\r\nVirtualMachinePlatform=1\r\nMicrosoft-Hyper-V-Hypervisor=2\r\n",
    );
    let reason = unavailable_reason(&wsl.status);
    assert!(
        reason.contains("disabled") && reason.contains("WSL2"),
        "{reason}"
    );
    assert_eq!(
        wsl.details,
        [
            "Windows Hypervisor Platform: disabled",
            "Virtual Machine Platform (WSL2): enabled",
            "Hyper-V: disabled",
        ]
    );

    let whp = probe_from_windows_features("HypervisorPlatform=1\nVirtualMachinePlatform=2\n");
    assert_eq!(whp.status, HypervisorStatus::Available(HypervisorKind::Whp));
    assert!(whp.device.is_none());
    assert_eq!(whp.details[2], "Hyper-V: unknown");

    // Hyper-V alone does not make WHP available, and WSL2 is not suggested without it.
    let hyperv = probe_from_windows_features(
        "HypervisorPlatform=3\nVirtualMachinePlatform=2\nMicrosoft-Hyper-V-Hypervisor=1\n",
    );
    let reason = unavailable_reason(&hyperv.status);
    assert!(
        reason.contains("absent") && !reason.contains("WSL2"),
        "{reason}"
    );

    // No answer at all, or a feature whose name only starts the same.
    for odd in ["", "garbage", "HypervisorPlatformX=1"] {
        let p = probe_from_windows_features(odd);
        assert!(!p.status.is_available(), "{odd}");
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use penumbra_hal::hypervisor::probe_kvm_at;
    use std::path::Path;

    fn reason(path: &Path) -> String {
        match probe_kvm_at(path).status {
            HypervisorStatus::Unavailable { reason } => reason,
            HypervisorStatus::Available(_) => panic!("{} must not be accepted", path.display()),
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "opens files with raw syscalls")]
    fn a_missing_device_is_unavailable_with_a_hint() {
        let r = reason(Path::new("/definitely/not/here/kvm"));
        assert!(r.contains("does not exist"), "{r}");
    }

    #[test]
    #[cfg_attr(miri, ignore = "opens files with raw syscalls")]
    fn a_regular_file_is_not_accepted_as_kvm() {
        let path = std::env::temp_dir().join(format!("penumbra-fake-kvm-{}", std::process::id()));
        std::fs::write(&path, b"").expect("create fake device");
        let r = reason(&path);
        std::fs::remove_file(&path).expect("remove fake device");
        assert!(r.contains("not the KVM character device"), "{r}");
    }

    #[test]
    #[cfg_attr(miri, ignore = "opens files with raw syscalls")]
    fn another_character_device_is_not_accepted_as_kvm() {
        let r = reason(Path::new("/dev/null"));
        assert!(r.contains("not the KVM character device"), "{r}");
    }

    #[test]
    #[cfg_attr(miri, ignore = "opens files with raw syscalls")]
    fn the_real_device_is_handed_over_when_present() {
        let p = probe_kvm_at(Path::new("/dev/kvm"));
        if let HypervisorStatus::Available(kind) = p.status {
            assert_eq!(kind, HypervisorKind::Kvm);
            let fd = p.device.expect("device").into_fd();
            drop(fd);
        }
    }
}
