# ADR-0065: Probe hardware virtualization before the lockdown, and hold the opened device as a capability

- **Status:** Accepted
- **Date:** 2026-12-02
- **Related:** ADR-0013 (`unsafe` forbidden), ADR-0040 / ADR-0043 (syscall lockdown, devices opened first), ADR-0047 (platform boundary), ADR-0056 (devices as capabilities), ADR-0060 (hybrid sandboxing, proposed), ADR-0064 (`SandboxBackend`), `TODO.md` `feat/hypervisor-probe`

## Context

The microVM tier of ADR-0060 can exist only where hardware virtualization is usable. Whether it is must be known, and the device opened, before the lockdown: afterwards `/dev/kvm` cannot be opened, as DRM and input could not be (ADR-0043).

ADR-0060 says the probe opens `/dev/kvm` and checks the API version. The API version check is a `KVM_GET_API_VERSION` `ioctl`. In `rustix` every `ioctl` pattern is constructed with `unsafe`, which ADR-0013 forbids in our code. The alternative is a crate such as `kvm-ioctls`, a new dependency for one number that every supported kernel reports as 12.

## Decision

- **A `hypervisor` module in `penumbra_hal`** (a platform crate, so it may use `rustix`). `probe()` returns a `HypervisorStatus` (`Available(kind)` or `Unavailable { reason }`) and, when available, the opened `HypervisorDevice`.
- **Linux:** open `/dev/kvm` read-write with close-on-exec, then check with `fstat` that it is a character device numbered 10:232. A regular file, or another device at that path, is not accepted. Errors map to reasons a person can act on: missing module or firmware setting, or no permission.
- **The API version is not queried.** The VMM that drives the device checks it. This departs from ADR-0060's wording to keep ADR-0013 and avoid a new dependency.
- **macOS and Windows report `Unavailable`** with the reason that Hypervisor.framework and WHP need FFI. Supporting them needs a decision on `unsafe` and is left to the microVM backend work.
- **`penumbrad` probes before the lockdown**, logs the status, and holds the device for the process's lifetime. Nothing consumes it yet. The microVM backend will take it, and a launcher can pass the descriptor to an external VMM with `into_fd`.
- **Possession of the device is the capability** to create virtual machines. It stays on the host side and never enters guest memory (invariant 1).

Rejected alternatives:

- **Probing lazily when a microVM is first requested.** The lockdown would already forbid the open.
- **Adding `kvm-ioctls` for the version check.** A dependency for a value that does not discriminate in practice.
- **Extending `penumbra_sys_abi` with a hypervisor device now.** It would change the ABI before there is a consumer.

## Consequences

- The tier's availability and the reason it is missing are known at boot, and can feed `SandboxRegistry::status()` when the microVM backend exists.
- The Linux path is tested on Linux only (CI; WSL locally). Without `/dev/kvm`, only the rejection paths are exercised.
- Hosts without Linux KVM have no microVM tier for now.
- Passing the device through `penumbra_sys_abi` (Milestone 5) is left open.
