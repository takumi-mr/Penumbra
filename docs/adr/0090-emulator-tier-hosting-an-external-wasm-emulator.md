# ADR-0090: The emulator tier hosts a deployment-supplied Wasm emulator behind a narrow host ABI

- **Status:** Accepted
- **Date:** 2026-12-04
- **Related:** ADR-0013 (`unsafe` forbidden), ADR-0048 / ADR-0049 / ADR-0050 (injected clock, storage and transport capabilities), ADR-0060 (hybrid sandboxing, proposed), ADR-0064 (`SandboxBackend`), ADR-0066 (guest ABI), ADR-0067 (microVM tier), `TODO.md` `feat/wasm-emulator-tier`

## Context

ADR-0060 proposes a CPU emulator inside Wasm as the fallback for OS-class work on hosts without hardware virtualization. ADR-0064 already reserved the `EmulatedWasm` tier and made it opt-in through `EmulationPolicy::Allow`, but nothing implemented it.

Existing emulators (TinyEMU, v86, container2wasm) are large C or mixed code bases with their own host interfaces. Writing one in this workspace and compiling it to Wasm is not possible as it stands: a Rust Wasm export needs an `unsafe` attribute, which ADR-0013 forbids. What the host must fix first, independently of the emulator chosen, is what an emulator may reach and how it is limited.

This ADR covers that first stage only. It does not choose an emulator and does not accept ADR-0060.

## Decision

- **We will host an emulator that the deployment supplies**, as a Wasm core module, in `EmulatedWasmBackend` in `penumbra_wasm`. No new dependency is added. `penumbrad` takes it with `--emulator-module <path>`, read before the lockdown; without it the tier is registered as unavailable.
- **Host ABI version 1** is the import module `penumbra_emu_v1` (`image_size`, `image_read`, `console_write`, `guest_call`, `guest_reply`) and the export `penumbra_emu_v1_run: () -> i32`. The version is part of both names. Any other import is refused when the backend is built.
- **The only way to affect the OS is the guest ABI.** `guest_call` carries the same wire messages as the microVM tier to a host-side `GuestProxy`, so the token stays on the host (invariant 1) and writes go to a `ShadowBranch` (invariant 4).
- **No clock, entropy, file or socket import.** A session is bounded by fuel (`SandboxLimits::cpu_budget`), a wall-clock limit enforced by epoch interruption, a linear-memory limit and a bounded console.
- **Slowness is visible.** `TierStatus` carries `SandboxTier::caveat()`, and the tier is selected only with `EmulationPolicy::Allow`.
- **Requests the tier cannot honour are refused**: a VFS view or allowed network hosts in the spec fail `start`.
- `SandboxReport` gains `console`, and `SandboxError` gains `DeadlineExceeded`.

Rejected alternatives:

- **A WASI preview 1 host, so that container2wasm output runs unchanged.** `wasmtime-wasi` is a large dependency that brings ambient files, clocks and randomness to be fenced off, and a hand-written subset cannot be verified before an emulator is chosen. An adapter can be added later under its own decision.
- **An in-process native emulator in Rust.** It would run guest-controlled execution outside the Wasm boundary that this tier exists to provide.
- **Bundling a third-party emulator now.** It needs a C toolchain, a licence review and speed measurements (`research/linux-in-wasm`) that are not done.

## Consequences

**Positive**

- The limits, the capability boundary and the tier choice are in place and tested before any large emulator arrives.
- A guest SDK that works over `virtio-vsock` needs only a transport over `guest_call` here.

**Negative / follow-up**

- No existing emulator speaks ABI version 1. Until one is ported or an adapter is written, the tier cannot boot Linux; the tests use small WAT stand-ins.
- The image bytes are passed to the emulator as they are. Sharing the microVM image manifest needs large files to be read through a storage capability.
- A real guest will need time and entropy. They must be added as imports backed by the injected `Environment`.
- The wall-clock limit cannot interrupt a host call that is already running.
- Console output is lost when a session ends with an error.
