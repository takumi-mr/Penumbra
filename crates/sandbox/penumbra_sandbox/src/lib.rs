//! Sandbox backend abstraction (ADR-0060, ADR-0064).
//!
//! Execution environments hide behind [`SandboxBackend`]. A backend takes a [`SandboxSpec`]
//! (an image, the capability held by the host, limits) and returns an isolated
//! [`SandboxSession`]. The `CapabilityToken` in the spec stays on the host side of every tier
//! (AGENTS.md invariant 1); guests never see it.
//!
//! This crate has no async runtime and no sandbox engine. The Wasmtime and emulator tiers live
//! in `penumbra_wasm`, the microVM tier in `penumbra_microvm`.

mod console;
mod manifest;
mod registry;
mod spec;

pub use console::{ConsoleHandle, ConsoleView};
pub use manifest::{ConsoleScript, GuestArch, ImageManifest, MAX_MEMORY_MIB, MAX_VCPUS};
pub use registry::{SandboxRegistry, TierStatus, UnavailableBackend};
pub use spec::{
    EmulationPolicy, ImageFormat, NetworkHandle, SandboxImage, SandboxLimits, SandboxReport,
    SandboxSpec, SandboxTier, TierAvailability, VfsHandle, WorkloadClass,
};

use std::future::Future;
use std::pin::Pin;
use thiserror::Error;

/// A boxed, sendable future (no `async-trait`, as elsewhere in the workspace).
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Typed sandbox errors, shared by every tier.
#[derive(Debug, Error)]
pub enum SandboxError {
    #[error("sandbox tier {tier} is unavailable: {reason}")]
    TierUnavailable { tier: SandboxTier, reason: String },
    #[error("no sandbox tier can run a {workload:?} workload: {reason}")]
    NoSuitableTier {
        workload: WorkloadClass,
        reason: String,
    },
    #[error("tier {tier} cannot run image format {format:?}")]
    UnsupportedImage {
        tier: SandboxTier,
        format: ImageFormat,
    },
    #[error("image failed to load: {0}")]
    ImageRejected(String),
    #[error("guest ran out of CPU budget (limit: {limit})")]
    OutOfCpuBudget { limit: u64 },
    #[error("guest exceeded its wall-clock limit of {limit_ms} ms")]
    DeadlineExceeded { limit_ms: u64 },
    #[error("guest trapped: {0}")]
    GuestTrapped(String),
    #[error("sandbox backend failure: {0}")]
    Backend(String),
}

/// One isolated execution. Sessions are disposable: authoritative state stays in the store.
pub trait SandboxSession: Send + std::fmt::Debug {
    /// The tier this session runs on.
    fn tier(&self) -> SandboxTier;

    /// The guest's console, on tiers that capture it. Take it before [`run`](Self::run): it
    /// stays readable afterwards, which is the only way to see the output of a session that
    /// ended with a [`SandboxError`].
    fn console(&self) -> Option<ConsoleHandle> {
        None
    }

    /// Runs the guest to completion and consumes the session.
    fn run(self: Box<Self>) -> BoxFuture<'static, Result<SandboxReport, SandboxError>>;
}

/// An execution environment that can start sessions.
pub trait SandboxBackend: Send + Sync + std::fmt::Debug {
    /// The tier this backend provides.
    fn tier(&self) -> SandboxTier;

    /// Whether the tier can start sessions now, and why not if it cannot.
    fn availability(&self) -> TierAvailability;

    /// Image formats this backend can run.
    fn supported_formats(&self) -> &'static [ImageFormat];

    /// Loads the image and prepares an isolated session. The guest has not run yet.
    ///
    /// # Errors
    /// Typed [`SandboxError`]s: unavailable tier, unsupported or rejected image.
    fn start(
        &self,
        spec: SandboxSpec,
    ) -> BoxFuture<'_, Result<Box<dyn SandboxSession>, SandboxError>>;
}
