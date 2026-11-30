# ADR-0040: Host syscall lockdown with Landlock and a seccomp denylist

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0007 (Wasm sandbox), ADR-0012 (Milestone 3), ADR-0013 (`unsafe` forbidden), ADR-0028 (VFS TOCTOU note), ADR-0030 (crate layering), `architecture_docs_part4.md` Milestone 3, `TODO.md` `feat/syscall-lockdown`

## Context

Milestone 3 (ADR-0012) requires that the host system calls of the Penumbra process are locked down with `seccomp-bpf` and Landlock. Until now every security guarantee below the Wasm sandbox has depended on the host OS. A bug in the store, the MCP router, `wasmtime` or `rustls` would run with all of the user's ambient authority: every file the user can read or write, `exec`, `ptrace`, namespaces and so on.

The headless runtime (store, MCP stdio server, Wasm sandbox, approval console) does not use the filesystem after start-up. It only needs memory, threads, stdio and loopback TCP. So it can give up almost all of its ambient authority.

Constraints:

- `unsafe_code = "forbid"` (ADR-0013) rules out calling `prctl`, `seccomp(2)` or `landlock_*` ourselves.
- Landlock (before ABI v8) and seccomp without TSYNC only restrict the calling thread and threads created after it. The lockdown must happen before tokio, rayon or anything else starts a thread.
- Developers run `penumbrad` on Windows, macOS and Linux kernels of different ages.

## Decision

We will add a `penumbra_lockdown` crate (`crates/platform/`) and apply it in `penumbrad` before the tokio runtime is built.

- **Landlock (filesystem).** Handle all filesystem access rights up to the newest ABI the crate knows (best effort), plus the signal and abstract-UNIX-socket scopes (ABI v6). Grant access only to the paths in `LockdownPolicy`. `penumbrad` grants none, so the process cannot open, create, delete, truncate or execute any file. Already-open descriptors (stdio, sockets) keep working.
- **seccomp-bpf (denylist for now).** The default action is allow. The following return `EPERM`:
  - `ptrace`, `process_vm_*`, `pidfd_getfd`
  - `execve` / `execveat`
  - namespace and mount calls (`unshare`, `setns`, `mount`, the new mount API, `pivot_root`, `chroot`, `*_handle_at`)
  - kernel modules, `kexec`, `reboot`, `bpf`, `perf_event_open`, `userfaultfd`, `io_uring_*`, keyrings, `personality`
  - system-wide settings (clock, hostname, swap, `syslog`, `acct`, `quotactl`, `vhangup`; `iopl`, `ioperm` and `uselib` on x86_64)
  - `clone` with any `CLONE_NEW*` flag
  - `socket` with a family other than `AF_UNIX`, `AF_INET` or `AF_INET6`
  - the `TIOCSTI` / `TIOCLINUX` terminal-injection ioctls

  `clone3` returns `ENOSYS`, because its flags sit behind a pointer and cannot be inspected. libc then falls back to `clone`. The filter is installed with TSYNC. Only x86_64 and aarch64 are supported, the Milestone 3 targets. libc lacks some syscall numbers on other architectures.
- **Allowlist later.** A strict seccomp allowlist is deferred to the PID 1 image (`feat/buildroot-image`). There the libc, kernel and process set are fixed and can be traced once. On developer machines an allowlist breaks whenever glibc, tokio or `wasmtime` starts using a new syscall, and the failure shows up as an obscure crash.
- **Modes.** `best-effort` is the default on every headless mode. It applies what the kernel supports and logs a warning if anything is missing. `strict` (`--lockdown=strict`) refuses to start unless seccomp is installed and Landlock's ABI v3 filesystem rights (which include `truncate`) are enforced as a hard requirement. `off` (`--no-lockdown`) disables both. On non-Linux hosts the report is `Unsupported`, and `strict` fails. `apply` refuses with `MultiThreaded` if more than one thread exists.
- **Windowed mode is excluded.** `--mini-app` uses the GPU driver and X11/Wayland, which need broad file and ioctl access. It will be covered when the compositor moves to DRM/KMS (`feat/drm-kms-backend`).
- **Dependencies.** `landlock` 0.4 (maintained by the Landlock kernel developers) and `seccompiler` 0.5 (rust-vmm, used by Firecracker) provide safe APIs over the raw syscalls. `libc` supplies the syscall numbers. `rustix` (already in the tree) is a dev-dependency so tests can call `socket(2)` safely. All are Linux-only target dependencies.

Rejected alternatives:

- **`libseccomp` bindings.** These need the C library installed at build and run time.
- **`extrasafe`.** A higher-level wrapper around the same two mechanisms, with less control over the rules and one more layer to audit.
- **Writing the BPF program and syscalls ourselves.** This needs `unsafe`.
- **seccomp `KILL_PROCESS` instead of `EPERM`.** A denylist hit is a bug or an attack. `EPERM` lets the runtime report it through its normal error paths rather than dying without a trace. The allowlist stage can revisit this.
- **Opt-in lockdown.** It would leave the default configuration unprotected.

## Consequences

**Positive**

- A compromise of the runtime can no longer read the user's files, `exec` a shell, attach to other processes, create namespaces or touch kernel interfaces. This closes the host-filesystem TOCTOU risk noted in ADR-0028, as long as the VFS stays in memory.
- The behaviour is tested in child processes with both outcomes: denied operations fail with the expected errno, and allowed operations (threads, loopback TCP, UNIX sockets, granted paths) still work. `penumbrad`'s boot demo and MCP stdio server are run under the lockdown in the integration tests.

**Negative / follow-up**

- Landlock ABI v4+ network rules are not used yet. The approval console binds an ephemeral port, so there is nothing fixed to allow-list. Outbound TCP is still possible.
- Host names cannot be resolved after the lockdown (`/etc/hosts`, `/etc/resolv.conf` are unreadable), so `--approve-console` must be given an IP address, which is what `penumbrad` prints.
- CPU counts can no longer be read from `/proc` and `/sys`. `penumbrad` sizes the tokio worker pool before the lockdown. rayon's global pool is created lazily afterwards and falls back to the CPU affinity mask, ignoring cgroup CPU quotas.
- New code that needs a file, a subprocess or a new kind of socket in the headless runtime must extend `LockdownPolicy` or this ADR's denylist explicitly.
- Landlock is `PartiallyEnforced` on kernels older than the newest ABI (WSL2 6.6 provides v3). `best-effort` logs this as a warning on every start.
