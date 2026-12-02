# ADR-0078: Sandbox attachment handles, guest ABI wire version 1, unified Wasm gateway, and `SandboxRegistry` in `penumbrad`

- **Status:** Accepted
- **Date:** 2026-12-02
- **Related:** ADR-0060 (hybrid sandboxing, proposed), ADR-0064 (`SandboxBackend`), ADR-0065 (hypervisor probe), ADR-0066 (guest ABI), ADR-0067 (microVM tier), ADR-0068 (microVM VFS sync), ADR-0073 (guest egress)

## Context

ADR-0064, ADR-0066, and ADR-0067 established the `SandboxBackend` abstraction, the shared `McpGateway`, and the Firecracker microVM backend, but left four concrete integration gaps:

1. `SandboxSpec` carried no VFS or network attachment descriptors.
2. The guest ABI wire protocol (`penumbra_guest_abi::wire`) had no version check, so an incompatible guest and host could misinterpret payloads.
3. The Wasm core-module path (`WasmSandboxEngine::run_guest`) still duplicated `dispatch_action` and `read_state` instead of delegating to `McpGateway`, and `PureWasmBackend` tests covered only core modules, not Wasm Components.
4. `penumbrad` still invoked `WasmSandboxEngine` directly and did not feed the pre-lockdown hypervisor probe into a `SandboxRegistry`.

## Decision

- **Capability-scoped attachment handles on `SandboxSpec`.** We add optional `vfs: Option<VfsHandle>` (VFS `mount_prefix` and `read_only`, defaulting to read-only) and `network: Option<NetworkHandle>` (`allowed_hosts` and optional host `gateway_id`, defaulting to no egress) to `SandboxSpec`. Neither carries host paths, raw sockets, or credentials, keeping `penumbra_sandbox` dependency-free and preserving AGENTS.md invariant 1.
- **Guest ABI wire version 1 in `Message.endpoint`.** `penumbra_guest_abi::wire` defines `WIRE_VERSION: u32 = 1` and writes it into `ipc.capnp`'s unused `Message.endpoint` field on every encoded request and response. Decoders reject any other version with `WireError::UnsupportedVersion`, and `GuestProxy` replies with `HOST_RC_UNSUPPORTED_VERSION` (`-7`) without terminating. This requires no schema change or Cap'n Proto codegen.
- **Single `McpGateway` for every Wasm path.** `WasmHostState<D>` in `penumbra_wasm::sandbox` now delegates `dispatch_action` and `read_state` to `McpGateway<D>`, matching the Component and microVM paths. `PureWasmBackend` tests now exercise `ImageFormat::WasmComponent` end to end as well.
- **`SandboxRegistry` and `UnavailableBackend` in `penumbrad`.** `penumbra_sandbox` provides `UnavailableBackend` so deployments can register an unavailable tier with its probe reason. `penumbrad` builds a `SandboxRegistry` with `PureWasmBackend` and `HardwareMicroVm` (either `MicroVmBackend` over `FirecrackerFactory` when KVM and `--firecracker-bin` / `--vm-images` are configured on Unix, or `UnavailableBackend` with the exact probe/configuration reason), logs every tier's status, and runs the boot demo through `SandboxRegistry::select`.

Rejected alternatives:

- **Adding a new `version` field to `schema/ipc.capnp`.** Requires Nix + `capnp` codegen regeneration for a single `u32` that `Message.endpoint` already provides on the guest ABI channel.
- **Passing concrete `TreeStorage` or `StreamNetwork` trait objects inside `SandboxSpec`.** Would pull storage/transport crates into `penumbra_sandbox` and violate its pure layering (`task core-purity`).

## Consequences

- Core-module Wasm, Component Wasm, and microVM guests all share one `McpGateway` implementation.
- Protocol version mismatches between host and guest fail deterministically at decode time rather than corrupting payloads.
- `penumbrad` exposes honest tier availability at startup and routes sandbox execution through `SandboxRegistry`.
- Remaining microVM deployment work (Firecracker jailer, privileged launcher for post-lockdown `exec`, CI KVM runner, pure-Rust safe VMM, and per-tier snapshots) remains tracked separately.
