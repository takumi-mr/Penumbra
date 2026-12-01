# ADR-0064: A `SandboxBackend` abstraction in its own crate, with Wasmtime as the `PureWasm` tier

- **Status:** Accepted
- **Date:** 2026-12-02
- **Related:** ADR-0007 (Wasmtime sandbox), ADR-0025 (component model), ADR-0030 / ADR-0033 (crate layering), ADR-0060 (hybrid sandboxing, proposed), `TODO.md` `feat/sandbox-backend-trait`

## Context

ADR-0060 proposes running OS-class work in hardware-virtualized microVMs and keeping tools and agents on Wasm, behind one abstraction. Today the only sandbox is `WasmSandboxEngine`, whose API is shaped by Wasmtime (`Module`, `Component`, fuel). A microVM tier cannot be added cleanly until callers go through something engine-neutral.

This ADR records only the first, tier-independent step: the abstraction and the Wasm adapter. It does not decide the open questions of ADR-0060 (the microVM backend, the `unsafe` path in its section 4, the guest ABI), which remain Proposed.

## Decision

- **A new crate, `penumbra_sandbox`.**
  - It depends only on `penumbra_capability`, `penumbra_core`, `serde` and `thiserror`. It has no async runtime and no engine, and `task core-purity` enforces that.
  - It holds `SandboxBackend`, `SandboxSession`, `SandboxSpec`, `SandboxReport`, the typed `SandboxError`, `SandboxTier` and a `SandboxRegistry`.
  - The traits use boxed futures and typed errors, as in the rest of the workspace.
- **Tools and agents always select the Wasm tier.** OS-class work selects a microVM, then emulation only if the policy is `EmulationPolicy::Allow`. Otherwise it is refused with a reason. The default policy is `Refuse`, so slowness is opt-in (ADR-0060 section 1).
- **Tier status is data.** `SandboxRegistry::status()` returns each registered tier with its availability and the reason when it is unavailable, so a tier that is not there cannot be mistaken for one that is.
- **The `CapabilityToken` travels in `SandboxSpec` and stays host-side.** Backends put it in their host state (the Wasmtime `Store`), and session `Debug` output never prints it (invariant 1).
- **`PureWasmBackend<D>` in `penumbra_wasm`** adapts the existing engine. It compiles the image when the session starts, so a bad image is rejected before anything runs, and it maps fuel exhaustion and traps onto `SandboxError`. `WasmSandboxEngine` stays public; existing callers are unchanged.

Rejected alternatives:

- **Putting the trait in `penumbra_wasm`.** A microVM backend would then depend on Wasmtime.
- **Making the trait generic over `StateDomain`.** It would not be usable as a trait object in a registry. Each backend holds its own `StoreHandle<D>` instead.
- **Selecting a tier from the image format.** A Wasm image can be OS-class work, and a tool can be shipped as a disk image. The workload class chooses the tier.

## Consequences

- A microVM or emulator tier can be added without touching callers. `penumbrad` can move to the registry later.
- `SandboxSpec` and `SandboxReport` are a new public surface that the microVM tier must also fit. `cpu_budget` is Wasm fuel today. Other tiers will need a defined meaning.
- Only the core-module and component paths exist. VFS and network handles are not in the spec yet and will be added with the microVM backend.
- ADR-0060 is not accepted by this change.
