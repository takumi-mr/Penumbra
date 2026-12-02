//! Hardware-virtualization probe (ADR-0065).

use penumbra_hal::hypervisor::{HypervisorKind, HypervisorStatus, probe};

#[test]
fn probe_reports_a_status_consistent_with_its_device() {
    let p = probe();
    match &p.status {
        HypervisorStatus::Available(kind) => {
            let device = p.device.expect("an available probe carries the device");
            assert_eq!(device.kind(), *kind);
        }
        HypervisorStatus::Unavailable { reason } => {
            assert!(p.device.is_none());
            assert!(!reason.is_empty(), "an unavailable status explains why");
        }
    }
}

#[cfg(not(target_os = "linux"))]
#[test]
fn non_linux_hosts_report_unavailable_with_a_reason() {
    let p = probe();
    assert!(!p.status.is_available());
    assert!(matches!(
        p.status,
        HypervisorStatus::Unavailable { ref reason } if reason.contains("Linux")
    ));
    let _ = HypervisorKind::Whp;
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
