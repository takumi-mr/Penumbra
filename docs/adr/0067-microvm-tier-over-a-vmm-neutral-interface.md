# ADR-0067: The microVM tier over a VMM-neutral interface, with Firecracker as the first VMM

- **Status:** Accepted
- **Date:** 2026-12-02
- **Related:** ADR-0013 (`unsafe` forbidden), ADR-0040 (syscall lockdown), ADR-0047 / ADR-0049 / ADR-0050 (platform boundary), ADR-0060 (hybrid sandboxing, proposed; this implements its section 4 path (a)), ADR-0064 (`SandboxBackend`), ADR-0065 (hypervisor probe), ADR-0066 (guest ABI), `TODO.md` `feat/microvm-backend`

## Context

ADR-0060 section 4 leaves a choice: (a) drive an external VMM process, or (b) write an in-process VMM on rust-vmm crates, which needs `unsafe`. It prefers (a) because ADR-0013 stays intact. The project wants (a) now and a pure, safe-Rust VMM later, so the code that depends on the VMM must be small and the replacement must be checkable, not just plausible.

## Decision

- **A VMM-neutral interface in `penumbra_microvm`**: `VmmFactory` (creates a configured VM), `Vm` (console, vsock listening, start, wait for exit, kill) and `VsockListener` / `VmStream`. It names no Firecracker concept: no API socket, jailer or seccomp profile. The crate touches no files, processes or sockets.
- **A conformance suite** (`penumbra_microvm::conformance`, feature `conformance`) that boots real guests and holds any `VmmFactory` to the same behaviour:
  - a guest that prints and halts is captured and reported `Halted`;
  - `kill` stops a running guest and is idempotent;
  - a VM starts once, and vsock ports are opened before the start;
  - bad configurations are rejected at `create` with a typed error;
  - a guest-initiated vsock connection carries bytes both ways;
  - a guest that crashes is reported `Failed`, not `Halted`.

  A replacement VMM is accepted when it passes this suite, and not before. The suite expresses guest programs through a fixture, because how a program is passed on a kernel command line belongs to the guest image, not the VMM.
- **`MicroVmBackend<D>`** implements `SandboxBackend` for the `HardwareMicroVm` tier over any `VmmFactory`.
  - An image is a manifest (JSON, unknown fields rejected) naming a kernel, a root disk and optional data disks as plain file names in an image store. A name with a separator or `..` is rejected. All guest disks are read-only. vCPU and memory are bounded.
  - It serves the guest ABI of ADR-0066 on vsock port 1024 with length-prefixed frames. The `CapabilityToken` stays in the host-side proxy.
  - For this tier, `SandboxLimits::cpu_budget` is a wall-clock budget in milliseconds. A guest that outlives it is killed and the session fails with `OutOfCpuBudget`. (This answers the open point of ADR-0064.)
- **`penumbra_vmm_firecracker`, a new platform crate**, is the only code that starts Firecracker and talks to it.
  - It spawns one process per VM with an empty environment, configures it over the API socket with a minimal HTTP/1.1 client (no new dependency), reads the serial console into a bounded log, and cleans the process and its directory on drop.
  - It is added to the platform crates of ADR-0047: it needs processes, files and Unix sockets, which other crates may not use (`task core-purity`, AGENTS.md section 4.1). It is Unix-only; elsewhere it is empty.
  - `unsafe` is not needed anywhere. Firecracker brings its own seccomp jail.
- **Firecracker, not the jailer, for now.** The jailer (chroot, cgroups, privilege drop) needs root. Adding it is deployment work, not interface work.

What real-VM testing found, now handled or documented:

- Firecracker does not close the API connection after replying, so a client must read the reply by `Content-Length`, not to the end of the stream.
- A block device is a whole number of 512-byte sectors; a shorter file reads as empty in the guest.
- Firecracker exits with status 0 when the guest restarts, including after a guest kernel panic with `panic=N`. A clean status alone cannot tell a shutdown from a crash, so the panic message on the console classifies the exit as `Failed`.

Rejected alternatives:

- **Letting `MicroVmBackend` speak Firecracker's API.** The next VMM would have to replace the backend, not a driver.
- **An in-process VMM now (path (b)).** It needs `unsafe` and an amendment to ADR-0013. The interface keeps it possible later.
- **Testing a replacement only against Firecracker's behaviour.** Quirks (such as the exit code above) would become requirements. The suite states requirements; quirks stay inside the driver.

## Consequences

- Replacing Firecracker with a pure-safe-Rust VMM means implementing three traits and passing the suite. The backend, the guest ABI and the image manifest do not change.
- **Not done:** `penumbrad` does not create this backend. Spawning Firecracker needs `exec`, which the lockdown denies (ADR-0040), so it must run before the lockdown or through a privileged launcher. Registering the tier in the registry, with the probe of ADR-0065, is follow-up work.
- **Not done:** guest disks are read-only, so a guest cannot yet change files. Connecting the VFS overlay (`virtio-fs` or a writable disk that becomes a `ShadowBranch`) is the next step.
- The suite and the end-to-end tests need `/dev/kvm`, a Firecracker binary, a kernel and a root disk with Python 3. They run only when `PENUMBRA_FIRECRACKER_DIR` is set, and otherwise pass as skipped, so ordinary CI is unaffected. The setup is in the crate's README. Running them in CI needs a runner with KVM and is a separate decision (it changes the CI setup, AGENTS.md section 5).
- The guest images used are Firecracker's published CI images, which have no published checksums. The hashes used for this work are recorded in the README.
