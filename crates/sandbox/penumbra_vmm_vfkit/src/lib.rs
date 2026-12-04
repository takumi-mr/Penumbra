//! vfkit behind the `penumbra_microvm` VMM interface (ADR-0099): the microVM tier on macOS.
//!
//! [vfkit](https://github.com/crc-org/vfkit) drives Apple's Virtualization.framework as an
//! external process, one per VM, so this crate needs no `unsafe`. The guest's `virtio-vsock`
//! connections arrive on Unix sockets, as with Firecracker, and its console is a log file.
//!
//! What differs from Firecracker, and is handled here:
//!
//! - The guest must **power off** to stop the VM. A restart starts the guest again.
//! - A kernel panic therefore does not stop the VM. It is recognised on the console, the VM is
//!   stopped and reported as failed.
//! - The kernel must be a `bzImage`, with the console on `hvc0`.
//! - Disks are refused: the driver cannot attach them read-only yet.
//!
//! This driver has **not** passed the VMM conformance suite, whose guests boot from a disk.
//!
//! This is a platform crate (ADR-0047): it spawns processes and uses files and Unix sockets.
//! Unix only. On other platforms the crate is empty. vfkit itself exists on macOS only.

#![cfg(unix)]

mod factory;
mod vm;
mod vsock;

pub use factory::{VfkitConfig, VfkitFactory};
pub use vm::CONSOLE_FILE_LIMIT;
