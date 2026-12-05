use penumbra_capability::CapabilityToken;
use penumbra_core::runtime_model::BranchId;
use serde::{Deserialize, Serialize};

/// Execution tiers (ADR-0060 section 1). Ordered fastest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SandboxTier {
    /// Hardware-virtualized microVM: near-native speed, needs `/dev/kvm`, HVF or WHP.
    HardwareMicroVm,
    /// A CPU emulator inside Wasm: runs native images, tens of times slower.
    EmulatedWasm,
    /// Wasmtime: tools, agents and pure computation. Portable, microsecond startup.
    PureWasm,
}

impl std::fmt::Display for SandboxTier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::HardwareMicroVm => "hardware-microvm",
            Self::EmulatedWasm => "emulated-wasm",
            Self::PureWasm => "pure-wasm",
        })
    }
}

impl SandboxTier {
    /// What people and agents must know before relying on this tier, if anything. Shown with the
    /// tier status, so no one assumes near-native speed where there is none (ADR-0060).
    #[must_use]
    pub fn caveat(self) -> Option<&'static str> {
        match self {
            Self::EmulatedWasm => Some(
                "emulated CPU: tens to over a hundred times slower than native, used only \
                 when the emulation policy allows it",
            ),
            Self::HardwareMicroVm | Self::PureWasm => None,
        }
    }
}

/// What kind of work is being run; this, not the image, picks the tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkloadClass {
    /// Tools, agents and pure computation. Always Wasm.
    ToolOrAgent,
    /// Needs a real OS: legacy Linux tools, builds, whole environments.
    OsClass,
}

/// Whether OS-class work may fall back to slow emulation when no microVM exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum EmulationPolicy {
    /// Refuse instead of running slowly. Slowness is opt-in.
    #[default]
    Refuse,
    Allow,
}

/// Whether a tier can start sessions now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TierAvailability {
    Available,
    Unavailable { reason: String },
}

impl TierAvailability {
    #[must_use]
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Available)
    }
}

/// Formats of runnable images.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ImageFormat {
    /// A Wasm core module (`os_mcp` host functions).
    WasmCoreModule,
    /// A Wasm component for the `penumbra:os` `agent` world (ADR-0025).
    WasmComponent,
    /// A native image, for the microVM and emulator tiers. The bytes are an
    /// [`ImageManifest`](crate::ImageManifest).
    DiskImage,
}

/// An image with its bytes (WAT text is accepted for the Wasm formats).
#[derive(Debug, Clone)]
pub struct SandboxImage {
    pub format: ImageFormat,
    pub bytes: Vec<u8>,
}

/// Resource limits of one session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxLimits {
    /// CPU budget. Deterministic Wasm fuel on the Wasm tiers (on the emulator tier it is spent by
    /// the emulator's own instructions); wall-clock ms on microVM.
    pub cpu_budget: u64,
}

/// Capability-scoped view of the VFS overlay attached to a sandbox session (ADR-0060 / ADR-0068).
///
/// Carries no host paths and no credentials: the host resolves `mount_prefix` against the
/// VFS domain and checks every edit against the host-held `CapabilityToken`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VfsHandle {
    /// VFS path prefix visible to the guest (for example `""` or `"src/"`).
    pub mount_prefix: String,
    /// Whether writes are refused at the attachment level (writes remain subject to the token).
    pub read_only: bool,
}

impl Default for VfsHandle {
    fn default() -> Self {
        Self {
            mount_prefix: String::new(),
            read_only: true,
        }
    }
}

/// Capability-scoped network egress attached to a sandbox session (ADR-0050 / ADR-0060 / ADR-0073).
///
/// Guests never receive raw sockets or credentials. Egress goes only through the host's
/// semantic L7 gateway and is restricted to `allowed_hosts`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct NetworkHandle {
    /// Hostnames (or `host:port`) the guest may reach through the host's L7 gateway.
    /// Empty means egress is denied.
    pub allowed_hosts: Vec<String>,
    /// Optional logical L7 gateway identifier on the host.
    pub gateway_id: Option<String>,
}

/// Everything needed to start a session.
///
/// `token` is held by the host side of the session and is never copied into guest memory.
#[derive(Debug, Clone)]
pub struct SandboxSpec {
    pub image: SandboxImage,
    pub agent_id: String,
    pub token: CapabilityToken,
    pub initial_branch: Option<BranchId>,
    pub limits: SandboxLimits,
    /// Entry function for core modules (ignored by components, which export `run`).
    pub entry: String,
    /// Optional VFS overlay attachment. `None` means no VFS workspace is attached.
    pub vfs: Option<VfsHandle>,
    /// Optional L7 network attachment. `None` means networking is disabled.
    pub network: Option<NetworkHandle>,
}

/// The result of a finished session, the same for every tier.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxReport {
    pub tier: SandboxTier,
    /// `Ok(())` for a clean finish, or the guest's own error text.
    pub outcome: Result<(), String>,
    /// Guest return code, if the image format has one (core modules).
    pub return_code: Option<i32>,
    pub cpu_budget: u64,
    pub cpu_consumed: u64,
    pub active_branch: Option<BranchId>,
    pub dispatched_count: u32,
    pub last_response_json: Option<serde_json::Value>,
    /// The end of the console output, on tiers that return it (the emulator tier).
    pub console: Option<String>,
}
