use crate::spec::{EmulationPolicy, SandboxTier, TierAvailability, WorkloadClass};
use crate::{SandboxBackend, SandboxError};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// One row of the tier status display, so no one assumes a tier that is not there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierStatus {
    pub tier: SandboxTier,
    pub availability: TierAvailability,
}

/// The backends of a deployment and the rule that picks one for a workload.
#[derive(Debug, Default, Clone)]
pub struct SandboxRegistry {
    backends: Vec<Arc<dyn SandboxBackend>>,
}

impl SandboxRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a backend. A later registration of the same tier replaces the earlier one.
    pub fn register(&mut self, backend: Arc<dyn SandboxBackend>) {
        self.backends.retain(|b| b.tier() != backend.tier());
        self.backends.push(backend);
    }

    /// Status of every registered tier, fastest first.
    #[must_use]
    pub fn status(&self) -> Vec<TierStatus> {
        let mut rows: Vec<_> = self
            .backends
            .iter()
            .map(|b| TierStatus {
                tier: b.tier(),
                availability: b.availability(),
            })
            .collect();
        rows.sort_by_key(|r| r.tier);
        rows
    }

    fn usable(&self, tier: SandboxTier) -> Option<Arc<dyn SandboxBackend>> {
        self.backends
            .iter()
            .find(|b| b.tier() == tier && b.availability().is_available())
            .cloned()
    }

    /// Picks the backend for a workload.
    ///
    /// - Tools and agents always run on the Wasm tier, even when a microVM exists.
    /// - OS-class work prefers a microVM, then emulation if the policy allows it,
    ///   and otherwise is refused with the reason (never silently run slowly).
    ///
    /// # Errors
    /// [`SandboxError::NoSuitableTier`] when no registered, available tier fits.
    pub fn select(
        &self,
        workload: WorkloadClass,
        emulation: EmulationPolicy,
    ) -> Result<Arc<dyn SandboxBackend>, SandboxError> {
        match workload {
            WorkloadClass::ToolOrAgent => {
                self.usable(SandboxTier::PureWasm)
                    .ok_or_else(|| SandboxError::NoSuitableTier {
                        workload,
                        reason: "the pure-wasm tier is not registered or not available".into(),
                    })
            }
            WorkloadClass::OsClass => {
                if let Some(b) = self.usable(SandboxTier::HardwareMicroVm) {
                    return Ok(b);
                }
                match emulation {
                    EmulationPolicy::Allow => {
                        self.usable(SandboxTier::EmulatedWasm).ok_or_else(|| {
                            SandboxError::NoSuitableTier {
                                workload,
                                reason: "no microVM and no emulator tier is available".into(),
                            }
                        })
                    }
                    EmulationPolicy::Refuse => Err(SandboxError::NoSuitableTier {
                        workload,
                        reason: "no hardware-virtualized microVM is available and slow \
                                 emulation is not allowed by policy"
                            .into(),
                    }),
                }
            }
        }
    }
}
