# ADR-0055: The `penumbra_sys_abi` crate and its host backend

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0013 (`unsafe` forbidden), ADR-0040 (syscall lockdown), ADR-0047 (OS system ABI; this is `feat/sys-abi-crate`), ADR-0054 (zero-copy IPC)

## Context

ADR-0047 fixed the design of the system ABI:

- a `no_std` + `alloc` crate of safe traits (`MemoryHal`, `IpcHal`, `TaskHal`, `DeviceHal`) over opaque `CapHandle`s;
- `penumbra_hal` as the Milestone 3–4 backend and `penumbra_hal_microkernel` as the Milestone 5 backend.

Writing the crate and its first backend raised questions that ADR-0047 left open:

- how shared memory is created and accessed safely;
- how handles are released;
- what transferring a handle means;
- which errors exist;
- how a later backend proves it keeps the same contract.

The host backend also has to stay free of `unsafe`.

## Decision

- **Crate.** `crates/core/penumbra_sys_abi` is `#![no_std]` with `alloc` and has no dependencies. CI builds it for `x86_64-unknown-none` and runs clippy for that target. `check-core-purity.sh` fails if it gains any dependency.
- **Additions and refinements to ADR-0047's surface (19 methods instead of about 17).**
  - `MemoryHal::create_shared_object(size)`: ADR-0047 could map a shared object but had no way to create one. The handle is shared by sending it over a channel.
  - `IpcHal::close_handle(cap)`: handles are explicit, so they need an explicit release.
  - `AbiError` gains:
    - `InvalidArgument`, for zero sizes, out-of-range windows and over-limit messages;
    - `BufferTooSmall { bytes, handles }`, which leaves the message queued;
    - `NotSupported`, for backend features that are not there yet.
  - `TaskHal::wait_on_address` returns a `WaitOutcome`: `Woken`, `ValueChanged` or `TimedOut`. Spurious wakeups are allowed, so callers re-check the word.
  - `OsPlatform` is implemented automatically for any type that implements the four traits.
- **Memory.**
  - `AnonymousRegion` owns private memory. It gives slice access (`bytes()`, and `bytes_mut()` only when the memory is `ReadWrite`) and unmaps when dropped.
  - `protect` changes the flags and keeps the contents, enforcing W^X: memory is never writable and executable at once.
  - `SharedMapping` deliberately offers no slices. Another task may write the same memory at the same time, so a `&[u8]` would be a data race. It offers `read_at` / `write_at` copies instead, and the backend must make concurrent access race-free.
  - Shared memory is never executable. Mapping it requires `read`, and mapping it writable also requires `write`.
- **Handles and IPC semantics.**
  - Attenuation can only narrow rights (`CapRights::attenuate`).
  - `send_msg` needs `write` on the endpoint. Attaching handles needs `grant` on the endpoint and on each attached handle.
  - The receiver gets **new handles with the same rights**, and the sender keeps its own handles (copy semantics). To pass on less, the sender attenuates first.
  - When every handle to one end of a channel is closed, the other end drains the remaining messages and then sees `PeerClosed`. Handles carried inside queued messages keep their end open.
  - Every call is non-blocking. A full queue returns `WouldBlock`.
- **Conformance suite.** The `conformance` feature of `penumbra_sys_abi` provides `memory`, `ipc`, `task`, `device` and `all`. These functions panic on any violation of the contract above. The host backend's tests run them, and `penumbra_hal_microkernel` will run the same ones.
- **Host backend: `penumbra_hal::sys_abi::HostPlatform`.** It contains no `unsafe`.

  | Area | Implementation |
  | :-- | :-- |
  | Anonymous memory, `protect` | `memmap2` (already in the lock file through Wasmtime; now a direct dependency of the HAL). `map_anon`, `make_read_only`, `make_exec` and `make_mut` are safe APIs. `DmaUncached` returns `NotSupported`. |
  | Handles | An in-process handle table with rights. Linux file descriptors cannot be narrowed below their open mode. |
  | Channels, shared objects | In-process queues and memory; `penumbrad` is a single process. Shared objects are `AtomicU8` bytes, so concurrent copies do not race. Cross-process `SCM_RIGHTS` / `memfd` comes later. |
  | Limits | 64 KiB and 64 handles per message, 256 queued messages per direction, 256 MiB per shared object. |
  | Wait and wake | Linux: `futex` through `rustix::thread::futex` (safe API, `thread` feature added). Other hosts: a per-address generation counter with a condition variable, which keeps the same no-lost-wakeup contract. |
  | Time, randomness | `Instant` and `SystemTime`; `getrandom`. |
  | Device acquisition, TPM signing | `NotSupported`. On the host, KMS and libinput are still used directly through `penumbra_hal::display` and `input`. Device capabilities and TPM signing are separate follow-ups. |

- **Nothing above the HAL uses the ABI yet.** As ADR-0047 says, the upper crates keep `std`, tokio and rayon; their ports onto the ABI are Milestone 5 work.

Rejected alternatives:

- **Slice access to shared mappings.** It is unsound when another task writes concurrently, and making it sound needs `unsafe`.
- **Move semantics for transferred handles.** This would require the sender to give up its handle in the same call. Copy plus attenuation is simpler and is what Zircon's `handle_duplicate` plus transfer provides in practice.
- **Mapping `NotSupported` device calls to `InvalidHandle`.** That would hide the difference between "this handle is wrong" and "this backend cannot do it yet".
- **A futex emulation shared by all hosts.** Linux has the real primitive, and the lockdown already allows it. The fallback exists only for development hosts.

## Consequences

**Positive**

- The boundary exists as code. It has no dependencies, is `no_std` (checked by CI), and is free of `unsafe`.
- The host backend passes the conformance suite on Linux (futex) and on Windows (fallback). The IPC part also runs under Miri.
- Host-specific tests cover:
  - message, handle and queue limits;
  - an endpoint in flight keeping its side open;
  - W^X when memory becomes executable;
  - two threads handing work over a channel with a futex word.
- Mutation checks: dropping the `grant` check on attached handles, or the rights check on shared mappings, fails the conformance suite.

**Negative**

- Shared memory is read and written through copies, one atomic byte at a time on the host. This is slow for large transfers; bulk paths keep using `penumbra_ipc`'s ring until a page-backed region exists.
- A message that carries a handle to its own channel creates a reference cycle in the host backend and is never freed.
- Device acquisition and hardware attestation return `NotSupported` on the host for now.
- Handle values are plain counters within the process, so they are not secrets. Isolation between tasks comes with a separate address space (Milestone 5), not from the values.
