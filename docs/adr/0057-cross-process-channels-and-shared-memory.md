# ADR-0057: Cross-process channels and shared memory on Linux kernel objects

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0040 (syscall lockdown), ADR-0047 (OS system ABI; its Linux backend table names Unix sockets with `SCM_RIGHTS` and `memfd`), ADR-0055 (host backend), ADR-0056 (device capabilities)

## Context

The host backend from ADR-0055 implemented channels and shared objects inside one process: in-memory queues and atomic byte arrays. Handles could not reach another process. ADR-0047's Linux row for `send_msg` / `recv_msg` is "Unix domain sockets with `SCM_RIGHTS`, plus `memfd` for shared memory".

Three constraints shape the implementation:

- **No `unsafe`.** `mmap` of a `memfd` and `OwnedFd::from_raw_fd` for inherited descriptors are both `unsafe`. rustix 1.x does offer safe `socketpair`, `sendmsg` / `recvmsg` with `SCM_RIGHTS`, `memfd_create`, `ftruncate`, seals, and `pread` / `pwrite`.
- **The lockdown denies `exec`** (ADR-0040), so `penumbrad` cannot start helper processes after locking down. The seccomp denylist does allow `socketpair`, `sendmsg`, `recvmsg` and `memfd_create`.
- **Miri has no sockets**, and CI runs Miri on Linux.

## Decision

- **Linux always uses kernel objects** (outside Miri). Other hosts and Miri keep the in-process implementation, so the same API and conformance suite apply everywhere.
  - `create_channel` returns the two ends of an `AF_UNIX` / `SOCK_SEQPACKET` socket pair (non-blocking, close-on-exec). `SEQPACKET` keeps message boundaries.
  - `create_shared_object` creates a `memfd`, sizes it with `ftruncate`, and seals it against shrinking and growing. `SharedMapping` reads and writes it with `pread` / `pwrite`; the ABI already offers only copies (ADR-0055), so no `mmap` is needed.
  - Both kinds of handle can be attached to messages, so they reach other processes as file descriptors through `SCM_RIGHTS`.
- **Message format:**

  ```text
  [handle count u16 LE][(kind u8, rights u8) × count][token 16 B × local handles][payload]
  ```

  The kinds are endpoint, shared memory and local. A receiver does not trust the sender:
  - the number of received descriptors must match the header;
  - each descriptor's type is checked with `fstat` (socket for endpoints, regular file for shared memory);
  - the size of shared memory is taken from `fstat`;
  - truncated or oversized messages are rejected.
- **`BufferTooSmall` without consuming.** The receiver first peeks at the message (`MSG_PEEK | MSG_TRUNC`, with no control buffer, so the kernel keeps the descriptors queued). Only when the caller's buffers are large enough does it receive the message, with `MSG_CMSG_CLOEXEC`. A per-socket lock keeps the peek and the receive together.
- **Errors map onto the ABI:**
  - `EAGAIN` → `WouldBlock`;
  - `EPIPE` / `ECONNRESET` → `PeerClosed` (sends use `MSG_NOSIGNAL`);
  - a zero-length read → `PeerClosed`, because every message has a header.
- **Process-local objects.** Device capabilities (ADR-0056) and other objects that exist only inside this process cannot become descriptors.
  - They travel as a one-time 128-bit random token, and the sender's process keeps the object in an in-flight table.
  - Only a receiver in the same process can redeem it. In another process the token is unknown, so the message is rejected with `InvalidArgument`.
  - A failed send withdraws its tokens.
  - This keeps ADR-0056's promise that device capabilities can be delegated over channels.
- **Rights across processes.**
  - Rights travel in the header and are enforced by the receiving process's handle table.
  - A Linux descriptor cannot be narrowed below its open mode, though, and a process that holds one can use it directly. So across processes, rights are advisory.
  - Isolation between processes comes from the Milestone 5 kernel, as ADR-0047 noted for handle rights.
- **The first connection uses a named Unix socket** (host API, outside the ABI).
  - `HostPlatform::listen_unix(path)`, `accept_unix(&listener, timeout)` and `connect_unix(path)` create `SEQPACKET` connections and return channel ends.
  - `accept_unix` also returns the peer's credentials as reported by the kernel (pid, uid, gid), so the caller can check who connected.
  - Dropping the listener removes its socket file.
  - Inheriting a descriptor from a parent is not offered, because taking ownership of a raw descriptor needs `unsafe`.
- `penumbra_hal` enables rustix's `net` and `event` features on Linux (`event` was previously only enabled by the `kms` feature).

Rejected alternatives:

- **Keeping channels in-process by default and adding cross-process ones separately.** Two kinds of channel would have different rules about which handles can be attached, and every caller would need to know which kind it holds.
- **`mmap` of the `memfd`.** It needs `unsafe`, and concurrent writers from another process would make slices unsound anyway.
- **Rejecting process-local objects on kernel channels.** That would break device delegation (ADR-0056) on Linux.
- **`SOCK_STREAM` with our own framing.** Message boundaries and the pairing of descriptors with their message would both be our responsibility. `SEQPACKET` gives both.

## Consequences

**Positive**

- Channel ends and shared memory can be handed to another process and used there. A test starts its own test binary as a child process, connects to it over a named socket, and checks:
  - the child receives shared memory and a channel end, writes into the parent's memory, and replies over the delegated channel;
  - the kernel-reported peer is the child's pid and the same uid;
  - a device token cannot be redeemed in the child;
  - after the child exits, the parent sees `PeerClosed`.
- The whole conformance suite (memory, IPC, tasks, devices, display, input) passes on the kernel backend on Linux and on the in-process backend on Windows and under Miri.
- Kernel channels also bring the kernel's handling of descriptor cycles: a channel end sent over its own channel is still freed.
- Mutation check: accepting an unredeemable token instead of rejecting the message fails the cross-process test.

**Negative**

- Each send, receive and shared-memory access is a system call, and a receive is two (peek, then receive). That is slower than the in-process queues for chatty traffic within one process. Bulk data should still use `penumbra_ipc`'s ring.
- The queue limit is now the socket buffer (bytes), not a fixed message count.
- Tokens for messages that are never received stay in the sender's in-flight table until the process exits.
- Rights are advisory across processes, as described above.
- Sockets created with `listen_unix` need a filesystem path. Using them under the lockdown requires granting that directory in `LockdownPolicy` when a mode first needs it.
