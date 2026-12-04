# ADR-0098: A microVM demo in the daemon, run without the lockdown

- **Status:** Accepted
- **Date:** 2026-12-04
- **Related:** [ADR-0040](0040-host-syscall-lockdown-with-landlock-and-seccomp.md), [ADR-0067](0067-microvm-tier-over-a-vmm-neutral-interface.md), [ADR-0068](0068-vfs-working-copy-sync-for-microvm-guests.md), [ADR-0078](0078-sandbox-spec-handles-wire-version-and-daemon-registry.md)

## Context

`penumbrad` registers the microVM tier (ADR-0078) but never starts a microVM: only the tests do. There is no way to see the tier work from the daemon. Starting Firecracker needs `exec`, which the syscall lockdown denies, and a launcher that would allow it does not exist yet.

## Decision

- **`penumbrad --microvm-demo`** seeds a VFS, runs the guest agent in a real microVM, lists the changes held in the `ShadowBranch`, and commits only if a person answers `y` on the terminal. Anything else, including the end of input, rejects the branch.
- **It runs only with `--no-lockdown`.** Without it the daemon refuses to start. The lockdown is never turned off implicitly.
- **It never falls back to the emulator tier** (`EmulationPolicy::Refuse`).
- **The image store is made by a separate step**, the `microvm_image` example of `penumbra_vmm_firecracker`, which writes the kernel and an initramfs with the agent. The daemon only names them in the image manifest.
- **The initramfs builder moves from a test into `penumbra_microvm::initramfs`**, as a pure function over bytes, so that the example and the tests share it.
- **A `microvm-demo` feature of `penumbrad`**, on by default, brings in `penumbra_vfs`. The PID 1 image builds without default features and does not include it.

Rejected alternatives:

- **Turning the lockdown off by itself when the demo is requested.** A security boundary would disappear without anyone asking.
- **A privileged launcher that starts VMs from a locked-down daemon.** It is the right way to deploy, and a separate piece of work.
- **The daemon building the image store at start-up.** It would add host file writes and a kernel path to the daemon for a demo.

## Consequences

- The path from a real guest to a human-approved commit can be run by hand on Linux with KVM, including inside WSL2.
- The daemon runs unconfined during the demo.
- The approval is a terminal prompt, not Secure Chrome. The changes are reversible, so no device signature is asked for.
- CI has no KVM runner, so the demo is checked only by hand.
