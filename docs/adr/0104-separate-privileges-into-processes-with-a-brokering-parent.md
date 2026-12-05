# ADR-0104: Separate privileges into processes on Linux, with a brokering parent that imposes each worker's lockdown

- **Status:** Proposed
- **Date:** 2026-12-05
- **Related:** ADR-0040, ADR-0043, ADR-0047, ADR-0057, ADR-0066, ADR-0085, ADR-0095, TODO.md `feat/privilege-separated-processes`

## Context

`penumbrad` is one process. A bug in `wasmtime` or in a guest-facing parser runs with everything the process holds: the store, capability secrets, and open devices and sockets.

ADR-0095 deferred splitting it to the Milestone 5 microkernel for two reasons: rights on handles that cross processes are only advisory on Linux (ADR-0057), and the lockdown denies `exec` (ADR-0040).

Both reasons can be avoided without a new kernel mechanism:

- Rights are advisory only when a worker is given the resource itself. The kernel does enforce that a process cannot use a descriptor it does not hold.
- Workers can be started before the parent gives up `exec`.

## Decision

We propose to split privileges on the current Linux kernel as follows.

### 1. The parent brokers; a worker holds no resource

The parent keeps the store, the capability tokens, the `McpGateway` and the open resources. A worker gets one channel to the parent and the bytes it needs to run. Every effect on the OS is a request that the parent checks against the token it holds.

- A descriptor for a resource is passed to a worker only if the worker may do with it everything the descriptor allows. `CapRights` in a message header is not relied on between processes.
- The parent treats everything a worker sends as untrusted input, including its reports. Facts about effects (the branch, the calls dispatched) come from the parent's own gateway. Figures only the worker knows (fuel consumed, return code) are advisory.

### 2. The parent imposes the lockdown; the worker does not declare it

A worker's restrictions are in force **before its first instruction**, and the worker cannot remove them:

1. The parent starts a dedicated launcher thread.
2. That thread restricts itself with Landlock and a seccomp filter, applied to that thread only.
3. It starts the worker from that thread. Linux keeps both restrictions across `clone` and `execve`.
4. The thread ends. The parent's other threads are not affected.

This needs no `unsafe`: it does not use `pre_exec`. The channel is handed over as the child's standard input, and the environment is cleared.

The restrictions must allow the one `execve` that starts the worker. Landlock therefore grants execute on the worker's executable only (plus the loader and libraries for a dynamically linked build; the static build of ADR-0046 needs neither). A worker may restrict itself further after starting, for example by denying `execve` altogether. That is defence in depth: no property above depends on it.

A worker's policy must be stricter than today's headless denylist: it creates no sockets and connects to none (a path-based `AF_UNIX` socket is not covered by the filesystem rules), starts no namespace, and opens no file it was not granted.

### 3. First worker: the Wasm sandbox runner

It covers the largest attack surface and already speaks a byte protocol to its host:

- The worker runs `wasmtime` with the module and limits it is sent.
- Guest ABI messages (ADR-0066) are forwarded to the parent, where `GuestProxy` and the token stay. The token then never enters the process that runs guest code, which strengthens invariant 1.
- The worker enforces fuel and memory limits. The parent enforces the wall-clock limit by killing the worker.

### 4. Starting workers after the parent is locked down

The first step starts a fixed number of workers before the parent's lockdown and does not replace one that dies. If that proves too limiting, a minimal launcher process, itself started before the lockdown and keeping only the right to execute the worker binary, will start workers on request. That is decided later.

### Order of work

1. A spike: a restricted thread starts a child, and tests show both what the child can still do and what is denied, including that it cannot reach the parent (signals, `ptrace`, `/proc`, sockets).
2. The per-thread restriction in `penumbra_lockdown` and the worker protocol.
3. The PureWasm tier in a worker, passing the existing sandbox tests.
4. The emulator tier, then the VMM runners, which need their own policies (`/dev/kvm`, executing the VMM).

Rejected alternatives:

- **A worker that locks itself down at start-up.** The kernel enforces it once applied, but it holds only if the start-up code applies it correctly and before reading anything untrusted, and the parent cannot check that.
- **Passing resource descriptors with a rights field.** A holder uses the descriptor directly.
- **A Penumbra kernel module.** It amounts to building a capability IPC mechanism in the kernel. It needs `unsafe`, follows unstable kernel APIs, turns bugs into kernel compromise and does not load on every target.
- **Binder.** It gives unforgeable object references in the mainline kernel, but needs `ioctl` and `mmap` with `unsafe`, and a kernel built with it.
- **BPF LSM.** It adds policy, not isolation we lack for this design, and needs a privileged loader.
- **Waiting for Milestone 5.** The microkernel is far off, and this separation is useful before it.

## Consequences

**Positive**

- A compromised sandbox runner reaches only what the parent's checks allow for its session's token.
- The boundary is enforced by the kernel, with mechanisms already in use.
- The same split carries over to a microkernel, where handle rights could then also be enforced by the kernel.

**Negative**

- Every guest call costs a round trip between processes. Large data (module bytes, disk images) needs a design of its own.
- Workers run under the same user as the parent. The isolation rests on Landlock and seccomp, not on separate identities. On kernels without Landlock ABI v6 (for example WSL2 6.6) signals are not scoped, so a worker could signal the parent unless seccomp restricts it.
- The seccomp rules are still a denylist (ADR-0040). The PID 1 allowlist (ADR-0085) forbids creating processes and would have to change.
- Linux only. Other hosts keep running the tiers in process.
- A second process type to build, test and ship.

## Open questions

- Nothing here has been tried. In particular, whether starting a process from a restricted thread works with the current filters (`clone3` returns `ENOSYS`) is for the spike.
- What `strict` mode requires of a worker, and whether a missing Landlock feature refuses to start it.
- Whether workers are mandatory in `strict` mode once they exist.
- How the emulator tier reads disk images: through the broker, or with read access to the image directory granted to the worker.

If accepted, this replaces ADR-0095's reason for deferring multi-process splitting to Milestone 5; ADR-0095's decision about apps on one screen is unchanged.
