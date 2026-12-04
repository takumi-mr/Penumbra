# ADR-0099: A vfkit driver for the microVM tier on macOS

- **Status:** Accepted
- **Date:** 2026-12-05
- **Related:** [ADR-0013](0013-forbid-unsafe-and-verify-with-miri.md), [ADR-0047](0047-os-system-abi-boundary.md), [ADR-0067](0067-microvm-tier-over-a-vmm-neutral-interface.md), [ADR-0097](0097-detect-macos-and-windows-hypervisors-through-system-tools.md), [ADR-0098](0098-microvm-demo-in-the-daemon.md)

## Context

macOS is detected as having Hypervisor.framework (ADR-0097), but has no microVM backend: Firecracker needs KVM. Calling Apple's frameworks directly needs `unsafe` (ADR-0013). On the Intel Mac used here (macOS 15), the following was found by trying:

- QEMU with HVF boots the guest, but QEMU on macOS has no `virtio-vsock`; the guest ABI could only travel over a virtio console.
- [vfkit](https://github.com/crc-org/vfkit), which drives Virtualization.framework, provides `virtio-vsock` on Unix sockets. It needs a `bzImage`. A kernel built from the Firecracker guest configuration prints nothing under it; the standard x86 configuration with virtio console and vsock boots.
- A guest that powers off stops the VM. A guest that restarts is started again.

## Decision

- **A new platform crate, `penumbra_vmm_vfkit`**, implements `VmmFactory` by running vfkit as an external process, one per VM, with an empty environment. It joins the platform crates of ADR-0047.
- **The interface and the guest ABI do not change.** vsock ports are Unix sockets, and the console is vfkit's log file, copied into the `ConsoleLog`. The VM is stopped if that file passes 64 MiB.
- **Exit mapping.** vfkit exiting with status 0 is `Halted`. A kernel panic on the console stops the VM and is `Failed`: otherwise the guest would restart forever.
- **The guest agent takes `--poweroff`**, and powers off when it is done instead of restarting.
- **Disks are refused.** No way to attach them read-only was established, and a writable disk would break the manifest's promise. Options are comma-separated, so paths and boot arguments with commas or quotes are refused as well.
- **The guest kernel is a flake package, `guest-kernel`**: `x86_64_defconfig` plus `os/kernel/guest-vfkit.config`.
- **`penumbrad` picks the VMM by the detected hypervisor**: Firecracker for KVM (`--firecracker-bin`), vfkit for Hypervisor.framework (`--vfkit-bin`).
- **vfkit is not yet an accepted VMM in the sense of ADR-0067.** The conformance suite boots guests from a disk, so it cannot run. The daemon logs a warning when it registers the driver.

Rejected alternatives:

- **QEMU with HVF and a virtio console.** No new tool on that Mac, but without vsock it changes the transport the interface and the conformance suite assume.
- **Bindings to Virtualization.framework or Hypervisor.framework.** They need `unsafe`.
- **Calling the driver accepted on the end-to-end tests alone.** ADR-0067 asks for the suite.

## Consequences

- The microVM tier and `--microvm-demo` work on a Mac with Virtualization.framework, with the same backend and guest ABI as on Linux.
- vfkit is an external tool that the operator provides. It is not a Cargo dependency and is not verified by `penumbrad`.
- A guest that restarts without panicking is only stopped by its time budget.
- If `penumbrad` is killed, its vfkit processes are not.
- Verified on one Intel Mac. Apple Silicon needs an uncompressed arm64 kernel and has not been tried.
- CI has no macOS job: the driver is tested there against a stand-in on Linux, and against real VMs only by hand.
- Follow-up: read-only disks, then the conformance suite.
