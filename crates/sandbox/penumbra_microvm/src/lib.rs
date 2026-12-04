//! The microVM sandbox tier (ADR-0060, ADR-0067).
//!
//! - [`vmm`]: the VMM-neutral interface (`VmmFactory`, `Vm`, `VsockListener`). A VMM is replaced
//!   by implementing these, and is accepted by passing [`conformance`].
//! - [`MicroVmBackend`]: the [`SandboxBackend`](penumbra_sandbox::SandboxBackend) over any
//!   `VmmFactory`. It serves the guest ABI over `virtio-vsock` and keeps the capability token on
//!   the host.
//! - [`initramfs`]: a pure builder of an initramfs that holds a static guest agent as init.
//!
//! This crate touches neither files nor processes nor sockets: a VMM implementation does, in a
//! platform crate (for Firecracker, `penumbra_vmm_firecracker`).

mod backend;
#[cfg(feature = "conformance")]
pub mod conformance;
mod console;
pub mod initramfs;
pub mod vmm;

pub use backend::{GUEST_ABI_PORT, MicroVmBackend, MicroVmManifest};
pub use console::{CONSOLE_CAPACITY, ConsoleLog};
pub use vmm::{DiskSpec, Vm, VmConfig, VmExit, VmStream, VmmError, VmmFactory, VsockListener};
