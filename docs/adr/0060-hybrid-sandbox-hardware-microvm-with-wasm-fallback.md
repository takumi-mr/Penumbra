# ADR-0060: Hybrid sandboxing: hardware-virtualized microVMs first, pure Wasm as the portable tier

- **Status:** Proposed
- **Date:** 2026-12-01
- **Related:** ADR-0007 (Wasmtime sandbox with host-held capabilities), ADR-0013 (`unsafe` forbidden), ADR-0025 (component model, `penumbra:os` WIT), ADR-0028 (VFS overlay), ADR-0040 (syscall lockdown), ADR-0047 / ADR-0055 / ADR-0056 (system ABI, devices as capabilities), ADR-0054 (Cap'n Proto IPC), ADR-0059 (native version history), `TODO.md` `research/linux-in-wasm`

## Context

Agents need to run more than pure Wasm guests. They need existing Linux tools, builds and whole OS environments. Today the only sandbox is Wasmtime (ADR-0007, ADR-0025). Its strengths are portability, startup in microseconds, fuel limits and capabilities held by the host.

`research/linux-in-wasm` compared three ways to run Linux inside it:

- a CPU emulator compiled to Wasm: runs existing binaries, but tens to over a hundred times slower than native;
- a Wasm-architecture Linux kernel: still research;
- a microVM outside Wasm: near-native speed, but it needs hardware virtualization.

The proposal is to use **hardware virtualization when it is available, and pure Wasm otherwise**, behind one abstraction. The tier would be chosen per environment and per workload.

Grounding the proposal in this codebase and in how the technologies actually work turns up several constraints:

- **`unsafe` is forbidden.** Driving KVM, Hypervisor.framework or WHP from our own process needs `unsafe` to map guest memory and to call the platform APIs. The rust-vmm crates expose `unsafe` APIs for exactly these steps.
- **The lockdown denies `exec`** (ADR-0040). Running an external VMM (Firecracker, Cloud Hypervisor) means starting it before the lockdown or through a privileged helper. `/dev/kvm` must also be opened before the lockdown, as DRM is (ADR-0043).
- **"The same guest image on both tiers" does not hold without emulation.** A microVM runs code for the host's instruction set; Wasm runs `wasm32`. A RISC-V image under KVM needs a RISC-V host. A `wasm32-wasi` unikernel cannot boot under KVM without a Wasm runtime inside the VM. Only an emulator-in-Wasm runs a native image on the Wasm tier, at the slowdown noted above.
- **Snapshots are not portable across tiers.** A microVM snapshot is guest memory plus vCPU and device state for one architecture and VMM. A Wasm snapshot is linear memory plus instance state.
- **Invariant 1** forbids putting a `CapabilityToken` or a key into guest memory, whether a VM's or a Wasm instance's.

## Decision (proposed)

### 1. One execution abstraction, with tiers chosen per workload class and environment

- **A `SandboxBackend` trait above `penumbra_sys_abi`.**
  - It takes an image, a capability (held by the host), and handles to the VFS view and the network capability. It returns an isolated session.
  - Following the repository's conventions, it uses boxed futures (no `async-trait`) and typed errors (no `anyhow`).
  - Tiers: `HardwareMicroVm` and `PureWasm`.
- **Pure Wasm stays the default for the existing workloads**, which are tools, agents and pure computation:
  - it starts in microseconds;
  - it limits work with fuel and epoch interruption;
  - it already runs everywhere.

  These workloads do not move to microVMs even when hardware virtualization is available.
- **The microVM tier is for workloads that need a real OS**: legacy Linux tools, builds, and whole environments for heavy experiments.
- **Probing at boot**, before the lockdown, decides whether the microVM tier exists:
  - Linux: open `/dev/kvm` and check the API version;
  - macOS: Hypervisor.framework;
  - Windows: WHP.

  The opened device becomes a capability, like DRM and input (ADR-0056). Without it, the microVM tier is reported as unavailable, with a warning.
- **Fallback for OS-class workloads without hardware virtualization** is explicit, not silent:
  - **an emulator-in-Wasm tier** (container2wasm / v86 / TinyEMU style) runs the same native image slowly, behind the same session interface; or
  - **refusal**, if the deployment disallows slow emulation.

  Tools that are used often should be built for WASI so they run natively on the Wasm tier (the legacy-coexistence policy in `architecture_docs_part3.md` §9.3).

### 2. The guest↔host ABI is unified at the message level, not at the image level

- **What guests see.**
  - Guests see one interface: the `penumbra:os` WIT world (ADR-0025), with MCP action dispatch, VFS access and capability-scoped services.
  - A guest SDK hides the transport, so guest code is the same on both tiers. It is built for each target: native for microVMs, `wasm32-wasi` for Wasm.
- **How calls travel.**
  - **Wasm tier:** calls are component-model host calls, as today.
  - **microVM tier:** the same calls are encoded as Cap'n Proto messages (ADR-0054) over `virtio-vsock`, or a shared-memory ring once page-backed regions exist.
  - A host-side proxy turns them into store dispatches.
- **Capabilities never enter guests.** The token is held by the host side of each session (the Wasmtime `Store` today; the VMM-side proxy for microVMs). The guest holds only an opaque session or endpoint. Token secrets and keys never enter guest memory (invariant 1).
- **Disk and network are capabilities on both tiers.**
  - A guest's file system is a view of the VFS overlay (virtio-fs or virtio-blk on microVMs). Its changes become VFS edits in a `ShadowBranch`, merged and committed through approval (ADR-0028, ADR-0059).
  - Networking is off, or goes through the L7 gateway and the transport capability (ADR-0050).

### 3. State and snapshots

- **Authoritative state stays in `OsCoreStore`, not in sandboxes.** Sessions are disposable: they read state through capabilities and emit actions.
- **Snapshots are per tier, used only to speed up startup**: microVM memory snapshots with copy-on-write restore, and Wasm instance pre-initialization. A snapshot never moves between tiers. The portable unit is the store state and the action log.

### 4. Hardware-virtualization backend and `unsafe`

The implementation ADR chooses one of two paths, and the choice is recorded explicitly:

- **(a) An external VMM process** (Firecracker or Cloud Hypervisor) is driven through its API socket. It is started before the lockdown, or by a small privileged launcher. Our code stays free of `unsafe`; the VMM brings its own seccomp jail.
- **(b) An in-process VMM on rust-vmm crates.** The `unsafe` this needs is confined to one platform crate, under a new ADR that supersedes ADR-0013 in part, with Miri and fuzzing.

Path (a) is preferred first, because it keeps ADR-0013 intact. Under Milestone 5, hardware virtualization becomes a kernel service exposed through the system ABI, and the backend moves behind `penumbra_sys_abi`.

### Rejected alternatives

- **A single image that runs unchanged on both tiers.** It only works by emulating on the Wasm tier, or by running a Wasm runtime inside the VM, so it is not a general rule.
- **Microsecond Wasm everywhere, emulating Linux by default.** Legacy workloads would run tens to a hundred times slower whenever virtualization is available.
- **microVMs for everything.** Small tools would pay roughly 50 ms of microVM startup and depend on KVM, and the sandbox would stop working in environments without virtualization.
- **Passing the `CapabilityToken` into the guest**, as in the sketch's `spawn_isolated_env(token, ...)`. It must stay on the host side (invariant 1).
- **Portable snapshots across tiers.** The formats are architecture- and VMM-specific; portability belongs to the store state.

## Consequences

**Positive**

- Agents can use real Linux tools at near-native speed where hardware virtualization exists. Everything else keeps Wasm's portability and microsecond startup.
- One guest SDK and one ABI cover both tiers. Capability checks, approval gates and the VFS stay the same no matter where code runs.
- This answers `research/linux-in-wasm`: microVM first for OS-class workloads, with emulator-in-Wasm or refusal as an explicit fallback.

**Negative / open questions**

- The microVM tier adds a VMM dependency (external process or in-process crates), guest kernels and images, `virtio-fs` or `virtio-blk` wiring to the VFS, and `virtio-vsock` plumbing. This is a large body of work.
- The `unsafe` choice in section 4 is a real decision: (a) needs a pre-lockdown or privileged launcher, while (b) needs to amend ADR-0013.
- Emulator-in-Wasm is slow. Deployments without virtualization will see that cost on OS-class workloads, or have them refused.
- Probing and the tier choice must be visible to people and agents, so no one assumes near-native performance when it is not there.
- Nested virtualization in clouds varies. CI may cover only the Wasm tier unless a runner with `/dev/kvm` is used.
