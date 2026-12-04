# ADR-0097: Detect macOS and Windows hypervisors through system tools

- **Status:** Accepted
- **Date:** 2026-12-04
- **Related:** [ADR-0013](0013-forbid-unsafe-and-verify-with-miri.md), [ADR-0047](0047-os-system-abi-boundary.md), [ADR-0065](0065-hypervisor-probe-before-lockdown.md), [ADR-0067](0067-microvm-tier-over-a-vmm-neutral-interface.md)

## Context

ADR-0065 probes only Linux KVM, and reports macOS and Windows as unavailable without looking, because Hypervisor.framework and the Windows Hypervisor Platform (WHP) are FFI that needs `unsafe`. So the boot log cannot say whether such a host has hardware virtualization at all.

Windows has more than one virtualization interface. WHP is the one a user-space VMM calls. The Virtual Machine Platform, which WSL2 uses, and Hyper-V are separate features: a host can run Linux containers in WSL2 while WHP is disabled.

## Decision

This amends the macOS and Windows part of ADR-0065.

- **Ask a system tool instead of calling the platform API.** `probe()` runs the tool by absolute path, with no input and a time limit, and parses its output in pure functions that are tested on every platform.
  - macOS: `/usr/sbin/sysctl -n kern.hv_support`.
  - Windows: Windows PowerShell reads the `InstallState` of `HypervisorPlatform`, `VirtualMachinePlatform` and `Microsoft-Hyper-V-Hypervisor` from `Win32_OptionalFeature`. This needs no administrator rights.
- **On Windows only an enabled WHP counts as available.** The state of all three features is returned in a new `HypervisorProbe::details` and logged. When WHP is not enabled but the Virtual Machine Platform is, the reason says that `penumbrad` run inside WSL2 can use KVM if `/dev/kvm` exists there.
- **Detection only.** These probes carry no `HypervisorDevice`: neither platform has a device to open before the lockdown. `penumbrad` registers the Firecracker backend only for KVM; for an available Hypervisor.framework or WHP it reports that there is no microVM backend yet.

Rejected alternatives:

- **Calling `hv_vm_create` or `WHvGetCapability` through bindings.** They need `unsafe` in our code (ADR-0013). This is to be decided with a VMM backend that needs these APIs anyway.
- **Adding a `sysctl` or WMI crate.** A dependency for one value each.
- **Checking that `WinHvPlatform.dll` exists.** It is present when the feature is disabled.
- **Counting WSL2 as available on Windows.** A native `penumbrad` cannot create a VM through it.
- **Passing the device through `penumbra_sys_abi`.** Still deferred, as there is no new consumer.

## Consequences

- The boot log says what the host offers and, on Windows, what to do instead.
- "Available" on macOS and Windows does not mean that a microVM can run there.
- The answer comes from an external program that is not verified beyond its path. Nothing grants authority from it; only the opened KVM device is a capability.
- The Windows query starts PowerShell and takes about a second at boot.
- Windows refuses the feature query to low-integrity processes, for example an executable built in a directory that carries a low mandatory label. The probe then reports unavailable, with that hint.
- CI has no macOS or Windows job, so the code that runs the tools is checked only by hand on real hosts. The parsers are tested in CI.
