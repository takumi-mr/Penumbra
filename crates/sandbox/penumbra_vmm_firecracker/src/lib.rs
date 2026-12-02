//! Firecracker behind the `penumbra_microvm` [`Vmm`](penumbra_microvm::Vm) interface (ADR-0067).
//!
//! Firecracker is an external process, one per VM. This crate starts it, configures it over its
//! API socket with a minimal HTTP/1.1 client, and maps its serial console, its vsock and its exit
//! onto the VMM-neutral traits. No Firecracker concept appears in those traits, so replacing it
//! with another VMM touches only this crate.
//!
//! This is a platform crate (ADR-0047): it spawns processes, uses files and Unix sockets, and so
//! it is the only place that does. The process must be started before the syscall lockdown
//! (ADR-0040), which forbids `exec`; wiring that into `penumbrad` is separate work.
//!
//! Unix only. On other platforms the crate is empty.

#![cfg(unix)]

pub mod api;
mod factory;
mod vm;
mod vsock;

pub use factory::{FirecrackerConfig, FirecrackerFactory};
