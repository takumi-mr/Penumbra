# ADR-0085: A seccomp allowlist for the PID 1 image

- **Status:** Accepted
- **Date:** 2026-12-03
- **Related:** ADR-0040 (host syscall lockdown), ADR-0046 (PID 1 image with Nix), ADR-0048 (injected clock and entropy), `TODO.md` `feat/syscall-lockdown`

## Context

ADR-0040 installs a seccomp denylist: every syscall is allowed except a list of dangerous ones. It deferred an allowlist to the PID 1 image, where the libc, the kernel and the process are fixed and can be traced once. On developer machines an allowlist would break whenever glibc, tokio or `wasmtime` starts using a new syscall. The PID 1 image (ADR-0046) now exists. It is a musl static `penumbrad` that boots, runs the demo under `--lockdown=strict` and powers off, and CI boots it in QEMU on every PR.

## Decision

- **`LockdownPolicy::syscall_allowlist`.** When set, a third seccomp filter is installed after the `clone3` filter and the denylist. A listed syscall is allowed, and anything else returns `ENOSYS`.
  - `ENOSYS` rather than `EPERM` or killing the process, so a libc can fall back to an older call. The boot check catches a missing syscall as a demo that does not finish.
  - The denylist still checks arguments: `clone` namespace flags, the `socket` family, `ioctl` requests and the `reboot` command. Where both filters apply, a denylist `EPERM` beats an allowlist `ALLOW`.
  - The allowlist goes in last because it does not allow `seccomp` itself. Seccomp returns the newest filter's value among equal actions, so a syscall that is on the denylist but not on the allowlist returns `ENOSYS` instead of `EPERM`.
- **Only threads may be created.** The allowlist accepts `clone` only with `CLONE_THREAD`, so the process cannot fork. The PID 1 runtime starts no child processes.
- **How the list was made.**
  1. The image's binary (`nix build .#penumbrad`) ran the boot demo under `strace -f` three times.
  2. Every syscall made after the last seccomp filter was installed went on the list.
  3. The PID 1 power-off (`sync`, `reboot`) was added.
  4. So was a short, commented margin of calls the same code makes in other environments: `clock_gettime`/`clock_nanosleep`/`nanosleep` when the vDSO cannot be used, `mremap`/`madvise` from musl's allocator, `openat`, `read`, `rt_sigreturn`, `getpid`/`tgkill` for an abort, and glibc's thread start (`rseq`, `set_robust_list`, `writev`) so the list does not depend on the libc.
  - `open` stays allowed because Landlock, not seccomp, decides which files open; the standard library expects `EACCES` there.
- **Scope.** x86_64 only (the image's architecture). On other architectures no allowlist is installed, `LockdownReport::seccomp_allowlist` is `false`, and `strict` fails. `penumbrad` asks for it only when it runs as PID 1. Developer machines keep the denylist alone, as ADR-0040 decided.
- **The boot check requires `seccomp_allowlist=true`**, so CI confirms on every PR that the image still boots and powers off under the allowlist.

Rejected alternatives:

- **`SECCOMP_RET_KILL_PROCESS` for unlisted syscalls.** A PID 1 that is killed panics the kernel. `ENOSYS` leaves the runtime's error paths, and the boot check, to report the failure.
- **Generating the list at build time from a trace.** That needs strace in the Nix build and a run of the binary during the build. A reviewed list in the source shows each syscall and why it is there.
- **Allowing `seccomp` so the allowlist can be installed first.** Every other syscall on the denylist would then keep its `EPERM`. But a process could also stack further filters. Neither matters for the image, and the shorter list is easier to review.

## Consequences

- The PID 1 runtime can reach only about forty syscalls, and it can no longer start a process, open a socket or use any syscall it did not need when the list was made.
- A change that makes the PID 1 path call a new syscall (a new dependency, a different tokio or `wasmtime` version, a demo step) fails the boot check until the list is updated. The comment above the list says how to take the trace again.
- The list covers the boot demo, which is everything PID 1 runs today. When PID 1 gains more modes (a network, the microVM tier), they need tracing too.
- `EPERM` versus `ENOSYS` for denylisted syscalls differs between PID 1 and other modes. Tests that check the denylist run without the allowlist.
