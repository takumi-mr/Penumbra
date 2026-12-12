# Architecture Decision Records

This directory records Penumbra's architecturally significant decisions. See [ADR-0000](0000-record-architecture-decisions.md) for the process and [ADR-0022](0022-criteria-for-writing-an-adr.md) for when an ADR is required, and copy [`template.md`](template.md) to write a new ADR.

Rules: ADRs are written in **English**, one decision per file, with the sections Status / Context / Decision / Consequences, kept concise. An accepted ADR is not rewritten; it is superseded by a new one. CI enforces this ([ADR-0087](0087-run-adr-guard-on-pull-request-with-base-script.md)): only the Status line of an accepted ADR may change, to `Deprecated` or `Superseded by ADR-XXXX`. Typo and link fixes require the `adr-amend` PR label. Run `task adr-check` locally.

| ADR | Title | Status |
| :-- | :---- | :----- |
| [0000](0000-record-architecture-decisions.md) | Record architecture decisions | Accepted |
| [0001](0001-object-capability-security-with-macaroon-tokens.md) | Object-capability security with HMAC-chained (macaroon) tokens | Accepted |
| [0002](0002-side-effect-levels-and-human-approval-gate.md) | Three side-effect levels and a human approval gate | Accepted |
| [0003](0003-single-writer-store-with-lock-free-snapshots.md) | Single-writer `OsCoreStore` with lock-free snapshot publication (CQRS) | Accepted |
| [0004](0004-pure-transitions-and-effects-as-data.md) | Pure transitions; side effects returned as data | Accepted |
| [0005](0005-shadow-branches-with-auto-rebase.md) | Copy-on-write `ShadowBranch` isolation with auto-rebase | Accepted |
| [0006](0006-dual-projection-from-a-single-guard-expression.md) | Dual Projection generated from a single guard expression | Accepted |
| [0007](0007-wasmtime-sandbox-with-host-held-capabilities.md) | Wasmtime sandbox with fuel limits and host-held capabilities | Accepted |
| [0008](0008-mcp-router-pinned-meta-tools-and-dynamic-filtering.md) | MCP router with pinned meta-tools and dynamic tool filtering | Accepted |
| [0009](0009-dynamic-risk-escalation-policy.md) | Dynamic risk escalation policy | Accepted |
| [0010](0010-loopback-approval-console.md) | Loopback-only interactive approval console | Accepted |
| [0011](0011-taffy-retained-layout-engine.md) | Taffy retained layout engine with enforced Secure Chrome Z-order | Accepted |
| [0012](0012-staged-roadmap-linux-first-microkernel-last.md) | Staged roadmap: user space on Linux first, microkernel last | Accepted |
| [0013](0013-forbid-unsafe-and-verify-with-miri.md) | Forbid `unsafe` code and verify core logic with Miri | Accepted |
| [0014](0014-development-workflow-and-release-automation.md) | Development workflow, CI gating and release automation | Accepted |
| [0015](0015-replace-im-with-imbl.md) | Replace `im` with `imbl` for persistent data structures | Accepted |
| [0016](0016-edge-cloud-sync-and-semantic-l7-gateway.md) | Edge–cloud sync over QUIC/gRPC and a Semantic L7 gateway | Proposed |
| [0017](0017-wgpu-three-layer-compositor.md) | `wgpu` three-layer instanced compositor | Accepted |
| [0018](0018-enforce-adr-immutability-in-ci.md) | Enforce ADR immutability in CI | Superseded by 0020 |
| [0019](0019-scene-ir-builder-with-spoof-rejection.md) | Scene IR builder with Secure Chrome spoof rejection and safe instance encoding | Accepted |
| [0020](0020-run-adr-guard-from-base-via-pull-request-target.md) | Run ADR Guard from the base branch via `pull_request_target` | Superseded by 0087 |
| [0021](0021-claude-md-as-symlink-to-agents-md.md) | `CLAUDE.md` as a symlink to `AGENTS.md` | Accepted |
| [0022](0022-criteria-for-writing-an-adr.md) | Criteria for writing an ADR | Accepted |
| [0023](0023-headless-wgpu-compositor-and-wgsl-shader.md) | Headless `wgpu` three-layer compositor and WGSL hatching shader | Accepted |
| [0024](0024-ui-component-proc-macro-pipeline.md) | `#[ui_component]` 4-stage procedural macro pipeline with Computed DAG and Dual Projection | Accepted |
| [0025](0025-wasm-component-model-without-bindgen.md) | Wasm Component Model guests via a WIT world, bound without `bindgen!` | Accepted |
| [0026](0026-winit-surface-compositor-and-secure-chrome-input-routing.md) | `winit` surface presentation and modal `Secure Chrome` input routing | Accepted |
| [0027](0027-adr-numbering-and-index-consistency-checks.md) | CI checks for ADR numbering and index consistency | Accepted |
| [0028](0028-vfs-cow-overlay-as-state-domain.md) | VFS copy-on-write overlay as a `StateDomain` with three-way merge on rebase | Accepted |
| [0029](0029-headless-gpu-snapshot-tests-and-lavapipe-ci.md) | Coarse-grid frame snapshot verification and headless lavapipe CI | Accepted |
| [0030](0030-split-pure-core-into-dependency-layered-crates.md) | Split the pure core into dependency-layered crates | Accepted |
| [0031](0031-semantic-l7-gateway.md) | Semantic L7 gateway with TLS termination, method/argument capability checks, and `.proto`-to-MCP projection | Accepted |
| [0032](0032-macros-reference-core-types-via-penumbra-core.md) | Procedural macros reference core types via `::penumbra_core` | Accepted |
| [0033](0033-extract-runtime-layer-crates.md) | Extract the runtime-layer crates and enforce their layering | Accepted |
| [0034](0034-miri-scope-and-test-colocation.md) | Two-tier Miri scope and test colocation | Accepted |
| [0035](0035-extract-ui-layer-crates.md) | Extract the UI-layer crates | Accepted |
| [0036](0036-extract-net-and-console-crates.md) | Extract the network gateway and approval console crates | Accepted |
| [0037](0037-replace-runtime-facade-with-penumbrad-binary.md) | Replace the `os_core_runtime` facade with the `penumbrad` binary | Accepted |
| [0038](0038-single-miri-tier.md) | Run Miri as one tier on every crate except `penumbrad` | Accepted |
| [0039](0039-tenant-registry-for-per-user-store-isolation.md) | Per-user store isolation via `TenantRegistry` | Accepted |
| [0040](0040-host-syscall-lockdown-with-landlock-and-seccomp.md) | Host syscall lockdown with Landlock and a seccomp denylist | Accepted |
| [0041](0041-hardware-attested-approval-of-irreversible-commits.md) | Require a device signature to commit irreversible effects, with a HAL crate for signers | Accepted |
| [0042](0042-drm-kms-output-and-libinput-physical-input.md) | DRM/KMS output by CPU copy and libinput physical input in the HAL | Accepted |
| [0043](0043-syscall-lockdown-for-the-kms-session.md) | Syscall lockdown for the DRM/KMS session | Accepted |
| [0044](0044-edge-primary-main-replication-log.md) | Edge-primary replication of Main as an HLC-stamped action log | Accepted |
| [0045](0045-quic-state-sync-service.md) | StateSyncService over QUIC streams with Protobuf framing and pinned mutual TLS | Accepted |
| [0046](0046-pid1-image-with-nix.md) | Headless PID 1 image built with Nix and verified in QEMU | Accepted |
| [0047](0047-os-system-abi-boundary.md) | A safe OS system ABI (`penumbra_sys_abi`) as the only path from upper layers to the kernel | Accepted |
| [0048](0048-injected-clock-and-entropy.md) | Inject the clock and entropy instead of reading the OS from the pure core | Accepted |
| [0049](0049-storage-capability-and-effect-context.md) | Reach host storage only through a granted capability, passed as an effect execution context | Accepted |
| [0050](0050-transport-capability-crates.md) | Reach the network only through a granted transport, with the host sockets in a platform crate | Accepted |
| [0051](0051-replicate-bulk-state-with-snapshots.md) | Carry the state that serde leaves out alongside replication snapshots (VFS blobs) | Accepted |
| [0052](0052-sync-keep-alive-and-reconnection.md) | Detect dead sync links with QUIC keep-alive and reconnect them automatically | Accepted |
| [0053](0053-penumbrad-sync-modes-and-node-identity.md) | penumbrad sync modes with a persistent node identity | Accepted |
| [0054](0054-zero-copy-ipc-with-capnp-on-a-shared-ring.md) | Zero-copy IPC with Cap'n Proto messages on a shared-memory ring | Accepted |
| [0055](0055-sys-abi-crate-and-host-backend.md) | The `penumbra_sys_abi` crate and its host backend | Accepted |
| [0056](0056-device-capabilities-and-evdev-input.md) | Display and input as device capabilities, with physical input read through evdev | Accepted |
| [0057](0057-cross-process-channels-and-shared-memory.md) | Cross-process channels and shared memory on Linux kernel objects | Accepted |
| [0058](0058-ast-semantic-merge-with-tree-sitter.md) | AST semantic merge for Rust sources with Tree-sitter | Accepted |
| [0059](0059-native-version-history-with-git-protocol-interop.md) | Native version history in the core, with Git as an external protocol | Proposed |
| [0060](0060-hybrid-sandbox-hardware-microvm-with-wasm-fallback.md) | Hybrid sandboxing: hardware-virtualized microVMs first, pure Wasm as the portable tier | Proposed |
| [0061](0061-delegated-approval-to-supervisor-agents.md) | Delegating branch approval to supervisor agents, within bounds the human sets | Proposed |
| [0062](0062-merkle-diff-verification-and-hlc-conflict-resolution.md) | Merkle diff verification of persistent state and HLC-based conflict resolution | Accepted |
| [0063](0063-state-centric-spatial-compositor-main-screen.md) | A state-centric spatial compositor as the main screen, with chat reduced to a pointer-bound intent bar | Proposed |
| [0064](0064-sandbox-backend-trait-and-pure-wasm-tier.md) | A `SandboxBackend` abstraction in its own crate, with Wasmtime as the `PureWasm` tier | Accepted |
| [0065](0065-hypervisor-probe-before-lockdown.md) | Probe hardware virtualization before the lockdown, and hold the opened device as a capability | Accepted |
| [0066](0066-guest-abi-crate-and-wire-format.md) | A tier-independent guest ABI: shared gateway, Cap'n Proto wire format, host proxy and guest SDK | Accepted |
| [0067](0067-microvm-tier-over-a-vmm-neutral-interface.md) | The microVM tier over a VMM-neutral interface, with Firecracker as the first VMM | Accepted |
| [0068](0068-vfs-working-copy-sync-for-microvm-guests.md) | Connect microVM guests to the VFS by syncing a working copy through the guest ABI | Accepted |
| [0069](0069-portable-simd-and-hardware-compute.md) | Portable SIMD and hardware compute support, kept deterministic and `unsafe`-free | Proposed |
| [0070](0070-bootstrap-root-provisioner-and-unprivileged-launcher.md) | Bootstrap with a Root Provisioner that delegates bounded authority, and an unprivileged launcher | Proposed |
| [0071](0071-physical-io-as-typed-hardware-endpoints.md) | Physical I/O as typed hardware endpoints, with the approval gate as the safety interlock | Proposed |
| [0072](0072-positioning-as-a-trusted-control-plane-for-agents.md) | Position Penumbra as a trusted control plane for autonomous agents, starting with safe development and deployment for other systems | Proposed |
| [0073](0073-credential-injection-and-guest-egress.md) | Hold credentials on the host and inject them at egress; give microVM guests network access only through the host, asking a human about unlisted destinations | Proposed |
| [0074](0074-self-extension-through-system-generations.md) | Extend the OS the way it deploys anything else, through approved system generations, and keep the trusted base out of reach | Proposed |
| [0075](0075-local-slm-offload-router.md) | Local SLM offload router for single-capability exploration and syntax checking | Accepted |
| [0076](0076-multi-domain-saga-coordinator.md) | Multi-domain Saga coordinator with shadow staging and reverse compensation | Accepted |
| [0077](0077-multi-language-and-block-ast-merge.md) | Multi-language Tree-sitter grammars (TOML, JSON, Markdown) and intra-function block merging in the VFS | Accepted |
| [0078](0078-sandbox-spec-handles-wire-version-and-daemon-registry.md) | Sandbox attachment handles, guest ABI wire version 1, unified Wasm gateway, and `SandboxRegistry` in `penumbrad` | Accepted |
| [0079](0079-binary-safe-vfs-merkle-tree.md) | Binary-safe VFS with a SHA-256 Merkle directory tree | Accepted |
| [0080](0080-prettier-for-markdown-formatting.md) | Format Markdown documentation with Prettier in local tasks and CI | Accepted |
| [0081](0081-vfs-commit-dag-history.md) | Retained commit DAG for Main, as VFS-native history | Accepted |
| [0082](0082-git-export-and-import-with-a-self-written-protocol-layer.md) | Git export and import with a self-written protocol layer behind a host-held remote capability | Accepted |
| [0083](0083-binary-and-incremental-guest-working-copy-sync.md) | Binary files and incremental sync for guest working copies | Accepted |
| [0084](0084-landlock-tcp-port-rules.md) | Restrict TCP bind and connect to allowed ports with Landlock ABI v4 | Accepted |
| [0085](0085-seccomp-allowlist-for-the-pid1-image.md) | A seccomp allowlist for the PID 1 image | Accepted |
| [0086](0086-typed-approval-proofs-and-provenance.md) | Typed approval proofs and approval provenance records | Accepted |
| [0087](0087-run-adr-guard-on-pull-request-with-base-script.md) | Run ADR Guard on `pull_request` using the base-branch checker script | Accepted |
| [0088](0088-store-side-approval-acceptance-policy.md) | A store-side acceptance policy for branch approvals | Accepted |
| [0089](0089-branch-decision-ledger.md) | A hash-chained ledger of branch approvals and rejections | Accepted |
| [0090](0090-emulator-tier-hosting-an-external-wasm-emulator.md) | The emulator tier hosts a deployment-supplied Wasm emulator behind a narrow host ABI | Accepted |
| [0091](0091-tinyemu-as-the-first-emulator.md) | TinyEMU (RISC-V) as the first emulator, built with Nix | Accepted |
| [0092](0092-guest-abi-channel-for-the-emulated-guest.md) | Reach the guest ABI from the emulated Linux over a second virtio console | Accepted |
| [0093](0093-boot-the-emulator-tier-in-ci.md) | Boot the emulator tier in CI | Accepted |
| [0094](0094-bitmap-text-and-kernel-owned-secure-chrome-text.md) | Built-in bitmap text, with kernel-owned text in Secure Chrome | Accepted |
| [0095](0095-multiple-apps-composed-as-cards-on-one-screen.md) | Multiple apps on one screen, composed as cards from their view trees | Accepted |
| [0096](0096-secure-enclave-approval-signer-with-ephemeral-keys.md) | A Secure Enclave approval signer with ephemeral keys, through `security-framework` | Accepted |
| [0097](0097-detect-macos-and-windows-hypervisors-through-system-tools.md) | Detect macOS and Windows hypervisors through system tools | Accepted |
| [0098](0098-microvm-demo-in-the-daemon.md) | A microVM demo in the daemon, run without the lockdown | Accepted |
| [0099](0099-vfkit-driver-for-the-microvm-tier-on-macos.md) | A vfkit driver for the microVM tier on macOS | Accepted |
| [0100](0100-windows-hello-approval-signer-with-a-persisted-rsa-key.md) | A Windows Hello approval signer with a persisted RSA key, through a PowerShell helper | Accepted |
| [0101](0101-tpm-approval-signer-speaking-tpm-commands-directly.md) | A TPM 2.0 approval signer that speaks TPM commands directly, with a PIN typed on the terminal | Accepted |
| [0102](0102-shared-image-manifest-read-through-a-storage-capability.md) | One image manifest for the native tiers, read through an image storage capability | Accepted |
| [0103](0103-give-the-emulated-guest-the-clock-but-no-entropy.md) | Give the emulated guest the host's clock, but no entropy yet | Accepted |
| [0104](0104-separate-privileges-into-processes-with-a-brokering-parent.md) | Separate privileges into processes on Linux, with a brokering parent that imposes each worker's lockdown | Proposed |
| [0105](0105-bind-a-shadow-branch-to-its-token-and-contributors.md) | Bind a ShadowBranch to the token that created it, and refuse approval by anyone who wrote into it | Accepted |
| [0106](0106-launch-and-close-apps-with-kernel-built-controls.md) | Launch and close apps with kernel-built controls, from a fixed catalog | Accepted |
