//! Tier selection and status (ADR-0060 section 1). Pure logic, so it also runs under Miri.

use penumbra_sandbox::{
    BoxFuture, EmulationPolicy, ImageFormat, SandboxBackend, SandboxError, SandboxRegistry,
    SandboxSession, SandboxSpec, SandboxTier, TierAvailability, WorkloadClass,
};
use std::sync::Arc;

#[derive(Debug)]
struct FakeBackend {
    tier: SandboxTier,
    availability: TierAvailability,
}

impl SandboxBackend for FakeBackend {
    fn tier(&self) -> SandboxTier {
        self.tier
    }
    fn availability(&self) -> TierAvailability {
        self.availability.clone()
    }
    fn supported_formats(&self) -> &'static [ImageFormat] {
        &[]
    }
    fn start(
        &self,
        _spec: SandboxSpec,
    ) -> BoxFuture<'_, Result<Box<dyn SandboxSession>, SandboxError>> {
        let tier = self.tier;
        Box::pin(async move {
            Err(SandboxError::UnsupportedImage {
                tier,
                format: ImageFormat::DiskImage,
            })
        })
    }
}

fn backend(tier: SandboxTier, available: bool) -> Arc<dyn SandboxBackend> {
    Arc::new(FakeBackend {
        tier,
        availability: if available {
            TierAvailability::Available
        } else {
            TierAvailability::Unavailable {
                reason: "no /dev/kvm".into(),
            }
        },
    })
}

fn registry(tiers: &[(SandboxTier, bool)]) -> SandboxRegistry {
    let mut r = SandboxRegistry::new();
    for (t, a) in tiers {
        r.register(backend(*t, *a));
    }
    r
}

#[test]
fn tools_stay_on_wasm_even_when_a_microvm_exists() {
    let r = registry(&[
        (SandboxTier::HardwareMicroVm, true),
        (SandboxTier::PureWasm, true),
    ]);
    let b = r
        .select(WorkloadClass::ToolOrAgent, EmulationPolicy::Refuse)
        .unwrap();
    assert_eq!(b.tier(), SandboxTier::PureWasm);
}

#[test]
fn os_class_prefers_the_microvm() {
    let r = registry(&[
        (SandboxTier::HardwareMicroVm, true),
        (SandboxTier::EmulatedWasm, true),
        (SandboxTier::PureWasm, true),
    ]);
    let b = r
        .select(WorkloadClass::OsClass, EmulationPolicy::Allow)
        .unwrap();
    assert_eq!(b.tier(), SandboxTier::HardwareMicroVm);
}

#[test]
fn os_class_without_microvm_is_refused_unless_emulation_is_allowed() {
    let r = registry(&[
        (SandboxTier::HardwareMicroVm, false),
        (SandboxTier::EmulatedWasm, true),
        (SandboxTier::PureWasm, true),
    ]);
    let refused = r
        .select(WorkloadClass::OsClass, EmulationPolicy::Refuse)
        .unwrap_err();
    assert!(matches!(refused, SandboxError::NoSuitableTier { .. }));
    assert!(refused.to_string().contains("emulation is not allowed"));

    let b = r
        .select(WorkloadClass::OsClass, EmulationPolicy::Allow)
        .unwrap();
    assert_eq!(b.tier(), SandboxTier::EmulatedWasm);
}

#[test]
fn emulation_allowed_but_not_registered_is_still_refused() {
    let r = registry(&[(SandboxTier::PureWasm, true)]);
    let err = r
        .select(WorkloadClass::OsClass, EmulationPolicy::Allow)
        .unwrap_err();
    assert!(matches!(err, SandboxError::NoSuitableTier { .. }));
}

#[test]
fn an_unavailable_wasm_tier_does_not_run_tools() {
    let r = registry(&[(SandboxTier::PureWasm, false)]);
    assert!(
        r.select(WorkloadClass::ToolOrAgent, EmulationPolicy::Allow)
            .is_err()
    );
    assert!(
        SandboxRegistry::new()
            .select(WorkloadClass::ToolOrAgent, EmulationPolicy::Allow)
            .is_err()
    );
}

#[test]
fn status_lists_every_tier_fastest_first_with_reasons() {
    let r = registry(&[
        (SandboxTier::PureWasm, true),
        (SandboxTier::HardwareMicroVm, false),
    ]);
    let rows = r.status();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].tier, SandboxTier::HardwareMicroVm);
    assert_eq!(
        rows[0].availability,
        TierAvailability::Unavailable {
            reason: "no /dev/kvm".into()
        }
    );
    assert_eq!(rows[1].tier, SandboxTier::PureWasm);
    assert!(rows[1].availability.is_available());
}

#[test]
fn registering_a_tier_again_replaces_the_earlier_backend() {
    let mut r = registry(&[(SandboxTier::HardwareMicroVm, false)]);
    r.register(backend(SandboxTier::HardwareMicroVm, true));
    assert_eq!(r.status().len(), 1);
    assert!(r.status()[0].availability.is_available());
}

#[test]
fn unavailable_backend_reports_reason_in_registry_status() {
    let mut r = SandboxRegistry::new();
    r.register(Arc::new(penumbra_sandbox::UnavailableBackend::new(
        SandboxTier::HardwareMicroVm,
        "/dev/kvm not found",
    )));
    let rows = r.status();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].tier, SandboxTier::HardwareMicroVm);
    assert_eq!(
        rows[0].availability,
        TierAvailability::Unavailable {
            reason: "/dev/kvm not found".into(),
        }
    );
    assert!(
        r.select(WorkloadClass::OsClass, EmulationPolicy::Refuse)
            .is_err()
    );
}

#[test]
fn vfs_and_network_handles_default_to_least_privilege() {
    let vfs = penumbra_sandbox::VfsHandle::default();
    assert!(vfs.read_only);
    assert_eq!(vfs.mount_prefix, "");

    let net = penumbra_sandbox::NetworkHandle::default();
    assert_eq!(net.allowed_hosts, Vec::<String>::new());
    assert!(net.gateway_id.is_none());
}
