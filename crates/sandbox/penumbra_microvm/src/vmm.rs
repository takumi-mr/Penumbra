//! The VMM-neutral interface (ADR-0067).
//!
//! Everything the microVM tier needs from a virtual machine monitor, and nothing specific to
//! one: no API-socket details, no jailer, no seccomp. An external process (Firecracker today)
//! and a future in-process, pure-safe-Rust VMM both implement these traits, and both must pass
//! the same [`conformance`](crate::conformance) suite.

use crate::console::ConsoleLog;
use penumbra_sandbox::{BoxFuture, TierAvailability};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;
use thiserror::Error;

/// A disk attached to the guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskSpec {
    /// Stable id, unique within the VM.
    pub id: String,
    pub path: PathBuf,
    pub read_only: bool,
}

/// What to create. Paths are host paths already resolved by the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmConfig {
    pub vcpus: u8,
    pub memory_mib: u32,
    pub kernel: PathBuf,
    pub boot_args: String,
    /// An initial RAM file system (a cpio archive) the guest boots into, if any.
    pub initrd: Option<PathBuf>,
    /// The disk the guest boots from, if any. It is attached first. A VM needs a root disk, an
    /// initrd, or both.
    pub root_disk: Option<DiskSpec>,
    /// Further disks, attached in order after the root disk.
    pub extra_disks: Vec<DiskSpec>,
    /// Whether the guest has a `virtio-vsock` device.
    pub vsock: bool,
}

/// Why a VM stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VmExit {
    /// The guest shut itself down or restarted.
    Halted,
    /// The host stopped it with [`Vm::kill`].
    Killed,
    /// The VMM or the guest failed.
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum VmmError {
    #[error("the VMM is unavailable: {0}")]
    Unavailable(String),
    #[error("invalid VM configuration: {0}")]
    InvalidConfig(String),
    #[error("cannot start the VMM: {0}")]
    Launch(String),
    #[error("the VMM rejected a request ({status}): {message}")]
    Api { status: u16, message: String },
    #[error("VMM i/o failure: {0}")]
    Io(String),
    #[error("not allowed in the VM's current state: {0}")]
    WrongState(String),
}

/// A byte stream between the host and the guest (one `virtio-vsock` connection).
/// Blocking, like the guest's own socket calls.
pub trait VmStream: Read + Write + Send + std::fmt::Debug {
    /// Limits how long a read blocks. `None` blocks without limit.
    ///
    /// # Errors
    /// [`VmmError::Io`] if the stream cannot apply the timeout.
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> Result<(), VmmError>;
}

/// The host end of a guest-initiated vsock port.
pub trait VsockListener: Send + std::fmt::Debug {
    /// Waits up to `timeout` for the guest to connect. `Ok(None)` means nobody connected yet.
    ///
    /// # Errors
    /// [`VmmError::Io`] if the listener failed.
    fn accept(&mut self, timeout: Duration) -> Result<Option<Box<dyn VmStream>>, VmmError>;
}

/// One virtual machine. Dropping it stops it and releases everything it holds.
pub trait Vm: Send + std::fmt::Debug {
    /// The guest's serial console output so far.
    fn console(&self) -> ConsoleLog;

    /// Opens `port` for connections from the guest. Call before [`Vm::start`], so that the guest
    /// cannot connect to a port that is not listening yet.
    ///
    /// # Errors
    /// [`VmmError::WrongState`] after the VM started, or [`VmmError::InvalidConfig`] if the VM
    /// has no vsock device.
    fn listen_vsock(&mut self, port: u32) -> Result<Box<dyn VsockListener>, VmmError>;

    /// Starts the guest. A VM starts once.
    ///
    /// # Errors
    /// [`VmmError::WrongState`] if it already started or exited.
    fn start(&mut self) -> BoxFuture<'_, Result<(), VmmError>>;

    /// Waits up to `timeout` for the VM to stop. `Ok(None)` means it is still running.
    ///
    /// # Errors
    /// [`VmmError::Io`] if the VMM cannot be observed.
    fn wait_exit(&mut self, timeout: Duration) -> BoxFuture<'_, Result<Option<VmExit>, VmmError>>;

    /// Stops the VM now. Idempotent: on a VM that already stopped it returns how it stopped.
    ///
    /// # Errors
    /// [`VmmError::Io`] if the VMM cannot be stopped.
    fn kill(&mut self) -> BoxFuture<'_, Result<VmExit, VmmError>>;
}

/// Creates VMs. This is the replaceable part: one implementation per VMM.
pub trait VmmFactory: Send + Sync + std::fmt::Debug {
    /// A short name for status displays, for example `firecracker`.
    fn name(&self) -> &'static str;

    /// Whether this VMM can create VMs now (the binary exists, KVM is usable, ...).
    fn availability(&self) -> TierAvailability;

    /// Creates a configured VM that has not started.
    ///
    /// # Errors
    /// [`VmmError::InvalidConfig`] for a bad configuration (a missing kernel, a duplicate disk id),
    /// otherwise a launch or API error. No VM is left behind on error.
    fn create(&self, config: VmConfig) -> BoxFuture<'_, Result<Box<dyn Vm>, VmmError>>;
}
