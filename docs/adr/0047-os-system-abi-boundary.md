# ADR-0047: A safe OS system ABI (`penumbra_sys_abi`) as the only path from upper layers to the kernel

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0012 (staged roadmap, Milestone 5), ADR-0013 (`unsafe` forbidden), ADR-0028 (VFS), ADR-0030 / ADR-0033 (crate layering), ADR-0037 (no `os_core_runtime`), ADR-0040 (syscall lockdown), ADR-0041 (attested approvals), ADR-0042 (KMS and libinput), ADR-0046 (PID 1 image), `architecture_docs_part4.md` Milestone 5, `TODO.md` `feat/hal-crate-split`

## Context

Milestone 5 replaces the Linux kernel with a capability microkernel (seL4, Zircon or our own). The goal is to move the upper layers to the new kernel without rewriting them:

- `OsCoreStore`, Wasmtime, wgpu, Taffy, and the L7 gateway and sync layers.

Porting glibc is not the answer. The host does not use POSIX as its programming model:

- Resources are capability handles and RPC/MCP.
- Memory and algorithms come from Rust's `core` and `alloc` (and the Wasm allocators).
- Distribution is static Rust binaries and Wasm components, not ELF shared objects.

What the kernel swap needs is a thin, fixed boundary that every OS interaction crosses. Only its backend changes between kernels.

**Where the repository is today:**

- OS-specific code is already concentrated in `penumbra_hal` (DRM/KMS, libinput, signers, PID 1 boot) and `penumbra_lockdown` (Landlock, seccomp).
- Some upper-layer crates still use the host directly:
  - sockets: `penumbra_console` and `penumbra_net` (tokio TCP), `penumbra_sync` (quinn UDP)
  - the host filesystem: `penumbra_vfs`'s disk effect (`std::fs`)
  - threads: tokio, rayon and `std::thread`.
- Wasmtime, tokio (via mio) and rayon call `mmap`, `epoll`, `futex` and similar through their own platform layers or through `std`, not through our code.
- The pure core reads the wall clock (`SystemTime`) and OS randomness (`Uuid::new_v4`).
- `penumbrad`'s PID 1 code called `mount` and `reboot` directly through `rustix`.

**Constraints:**

- `unsafe_code = "forbid"` (ADR-0013). Traits with `unsafe fn` or raw pointers cannot be declared or used.
- `io_uring` is denied by the seccomp denylist (ADR-0040).

## Decision

### 1. The boundary crate and its backends

Following the repository's naming:

| Design name | Crate | Role |
| :-- | :-- | :-- |
| `os_sys_abi` | `penumbra_sys_abi` (`no_std` + `alloc`) | Traits and handle types only; no OS code |
| `os_hal_linux` | `penumbra_hal` (`linux` modules) | Milestones 3–4 backend: Linux syscalls through safe-API crates |
| `os_hal_microkernel` | `penumbra_hal_microkernel` | Milestone 5 backend |

### 2. The trait surface is entirely safe

There are no `unsafe fn` declarations, raw pointers or `extern "C"` callbacks:

- Memory is handed out as an owned region type with safe slice access. Dropping it unmaps.
- Waiting uses `&AtomicU32`.
- Threads take a `Box<dyn FnOnce() + Send>`.

That keeps every caller inside ADR-0013. Any `unsafe` a Milestone 5 backend cannot avoid (page tables, raw IPC registers) will be decided in its own ADR at that time. ADR-0013 is unchanged now.

### 3. Four areas, about 17 methods

Kernel objects are opaque `CapHandle(u64)` values carrying `CapRights { read, write, execute, grant }`. There are no file descriptors, paths, `fork` or raw sockets in the interface. Errors use one `AbiError` enum: `PermissionDenied`, `InvalidHandle`, `OutOfMemory`, `WouldBlock`, `PeerClosed`, `HardwareFault`.

| Trait | Methods | Notes |
| :-- | :-- | :-- |
| `MemoryHal` | `map_anonymous(size, flags)`, `protect(&mut region, flags)`, `map_shared_object(cap, offset, size, flags)` (unmap on drop) | `MemoryFlags`: `ReadOnly`, `ReadWrite`, `ReadExecute` (W^X for JIT and AOT code), `DmaUncached`. Executing mapped code stays inside Wasmtime. |
| `IpcHal` | `create_channel()`, `attenuate_handle(cap, rights)`, `send_msg(endpoint, bytes, caps)`, `recv_msg(endpoint, out_bytes, out_caps)` | Message bytes plus delegated capability handles, without blocking. |
| `TaskHal` | `spawn_thread(Box<dyn FnOnce() + Send>)`, `wait_on_address(&AtomicU32, expected, timeout)`, `wake_address(&AtomicU32, count)`, `monotonic_now_ns()`, `realtime_now_ns()` | `realtime_now_ns` is added because the HLC uses wall-clock milliseconds. |
| `DeviceHal` | `acquire_nic_dma_ring(cap)`, `acquire_display_surface(cap)`, `acquire_input_device(cap)`, `sign_hardware_attestation(tpm_cap, &[u8; 32], out_sig)`, `fill_random(out)` | Two additions:<br>• Physical input is the root of `Origin::Human` (ADR-0042).<br>• Randomness is needed for keys, nonces and IDs. |

`OsPlatform` is the blanket combination of the four traits.

### 4. Who uses the traits

`OsCoreStore` is **not** made generic over `P: OsPlatform`. The store does no memory, thread or device syscalls itself. Threading `P` through every type would change the upper layers, which is exactly what this ADR avoids.

- **`MemoryHal` and `TaskHal`** are used by the platform ports underneath the upper layers:
  - a Rust `std` target for the microkernel (the PAL)
  - Wasmtime's custom-platform support
  - a replacement for mio's event loop.

  The upper crates keep using `std`, tokio and rayon unchanged. The ports and the GPU driver question are Milestone 5 work and are listed below.
- **`IpcHal` and `DeviceHal`** are used by our own runtime crates through the existing HAL abstractions:
  - The ADR-0041 `ApprovalSigner` stays the store-facing interface. A TPM or Secure Enclave signer implements it by signing the SHA-256 of the `ApprovalChallenge` bytes with `sign_hardware_attestation`, so the P-256 verification is unchanged.
  - `KmsDisplay` and `LibinputSource` (ADR-0042) become the Linux implementations of the display and input acquisition.
  - The user-space network stack (`feat/userspace-net-stack`) sits on the NIC DMA ring.

### 5. Linux backend

| Method | Linux backend |
| :-- | :-- |
| `map_anonymous` / `protect` | `mmap` / `mprotect` via `rustix` |
| `attenuate_handle` and handle rights | A user-space handle table in the process. Linux file descriptors cannot be narrowed beyond their open mode; process-wide limits remain Landlock and seccomp (ADR-0040). |
| `send_msg` / `recv_msg` | In-process channels inside `penumbrad`. Across processes, Unix domain sockets with `SCM_RIGHTS`, plus `memfd` for shared memory. **Not io_uring**, which ADR-0040 denies. |
| `wait_on_address` / `wake_address` | `futex` |
| `acquire_nic_dma_ring` | AF_XDP or VFIO (later) |
| `acquire_display_surface` / `acquire_input_device` | DRM/KMS and libinput (ADR-0042) |
| `sign_hardware_attestation` | TPM 2.0 via `/dev/tpmrm0` (`feat/hal-tpm-signer`) |
| `fill_random` | `getrandom` |

The Milestone 5 backend maps these onto capability-space mint and derive, kernel IPC endpoints and notifications, page-table and IOMMU mappings, and TPM MMIO.

### 6. Dependency rule, enforced now

Only the platform crates `penumbra_hal` and `penumbra_lockdown` may have a direct dependency on an OS binding crate: `libc`, `rustix`, `nix`, `winapi`, `windows-sys` or `windows`.

- `check-core-purity.sh` checks this for every workspace member, read from `Cargo.toml`, so new crates are covered automatically. It looks at direct normal dependencies on all targets.
- To comply, this change moves `penumbrad`'s PID 1 `mount`, `sync` and `reboot` calls into `penumbra_hal::boot`. `penumbrad` now only decides when to call them.

### 7. Transitional exceptions

These upper-layer uses of host facilities are not yet behind the boundary and are tracked as follow-ups. New code must not add more of them.

- **Host sockets** in `penumbra_console`, `penumbra_net` and `penumbra_sync`. They move behind a transport trait, and in Milestone 5 onto the user-space stack.
- **Host filesystem** in `penumbra_vfs`'s disk effect. Persistent state belongs in the store (copy-on-write and content-addressed today, Merkle-DAG with `feat/merkle-hlc-sync`) and is flushed to a storage capability, not to host paths.
- **Wall clock and randomness** in the pure core. They move behind an injected clock and entropy source, which also helps deterministic tests.

**Rejected alternatives:**

- **The proposed trait signatures with `unsafe fn`, raw pointers and `extern "C"` thread entry points.** They cannot be written under ADR-0013. Relaxing ADR-0013 for the HAL now would weaken a core invariant before there is a backend that needs it.
- **`io_uring` for Linux IPC.** It is denied by ADR-0040, and it bypasses seccomp for many operations.
- **Making `OsCoreStore` and the runtime generic over `P: OsPlatform`.** It threads a type parameter through every layer, yet the OS calls happen beneath them in `std`, mio and Wasmtime.
- **Porting glibc or musl as the host libc on the microkernel.** The host does not use POSIX. Legacy Linux programs remain a separate, open question (`research/linux-in-wasm`) and are not covered by this ADR.

## Consequences

**Positive**

- The kernel-dependent surface is named, small and safe, and CI already prevents new direct OS bindings outside the platform crates.
- Existing pieces line up with the boundary: the HAL's KMS, input and signers; the lockdown; the PID 1 boot code; the static headless build (ADR-0046).

**Negative / follow-up** (added to `TODO.md`)

- `feat/sys-abi-crate`: create `penumbra_sys_abi` and implement it in `penumbra_hal` for Linux.
- `refactor/transport-boundary`: move console, gateway and sync sockets behind a transport trait.
- `refactor/vfs-storage-capability`: move the VFS disk effect behind a storage capability.
- `refactor/core-clock-entropy`: inject the clock and entropy into the pure core.
- Milestone 5 `feat/std-pal-port`: a `std` target, the mio replacement and the Wasmtime custom platform on `penumbra_sys_abi`. Their `unsafe` needs will be decided in that ADR.
- Milestone 5 `research/gpu-driver-on-microkernel`: wgpu needs a Vulkan driver, today Mesa. "No changes to wgpu" holds only if such a driver exists on the new kernel, which is open.
- Only direct dependencies are checked. Transitive OS access through tokio, mio, quinn and Wasmtime is the PAL port's job.
