# ADR-0012: Staged roadmap: user space on Linux first, microkernel last

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** `architecture_docs_part4.md` §12, `TODO.md`

## Context

OS projects often stall on bootloaders and drivers before any user-visible value exists. Penumbra's core value lies in user-space semantics: capabilities, branches, Dual Projection and the sandbox.

## Decision

We will deliver in five milestones and reuse a stable kernel until the upper layers are complete.

1. Headless MCP core and Wasm sandbox, running as a normal process on macOS or Linux. CLI approval (ADR-0010).
2. Declarative UI and `wgpu` compositor as a windowed app (`wgpu` + `winit`).
3. Minimal Linux with the compositor and store running as PID 1 over DRM/KMS. Syscalls are locked down with `seccomp-bpf` and Landlock.
4. Edge/cloud sync over QUIC and gRPC, with hardware-attested approvals (ADR-0016).
5. The Linux kernel is replaced with a capability microkernel (seL4, Zircon, or a Rust microkernel).

Progress is tracked in `TODO.md`.

## Consequences

- Each milestone produces something runnable and testable on developer machines.
- Upper layers must avoid POSIX dependencies so that the microkernel swap in Milestone 5 is feasible.
- Security guarantees before Milestone 3 depend on the host OS.
