# ADR-0043: Syscall lockdown for the DRM/KMS session

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0040 (syscall lockdown), ADR-0042 (DRM/KMS output and libinput), `TODO.md` `feat/drm-kms-backend`

## Context

ADR-0040 locks down every headless `penumbrad` mode with Landlock (no filesystem access) and a seccomp denylist. It excluded the windowed mode and deferred the full-screen mode to the DRM/KMS work. ADR-0042 added `penumbrad --kms`, which runs without any lockdown.

The KMS session needs more than the headless runtime:

- the DRM card and input devices, including hot-plugged `/dev/input/eventN`
- the GPU driver: the Vulkan loader reads ICD files and `dlopen`s the driver, which reads `/sys` and the render node
- udev data for input hot-plug.

The lockdown must still be applied while the process has a single thread (ADR-0040). But Vulkan drivers start threads as soon as they load, and the tokio runtime starts worker threads.

## Decision

**Order of start-up in `--kms` mode:**

1. Open the DRM card (as master) and libinput. Libinput opens the udev seat and its netlink monitor socket at this point. Neither creates threads. `KmsDevices::open` in the shell does this.
2. Apply the lockdown with `LockdownPolicy::display_session(mode)`.
3. Build the tokio runtime and the GPU compositor. The Vulkan driver loads under the lockdown.

**`display_session` policy.** Paths that do not exist are ignored, so one list covers different distributions.

- **Read-write:** `/dev/dri` (render node) and `/dev/input` (hot-plug). Execution is never allowed.
- **Read-only:**
  - shared libraries: `/usr/lib*`, `/lib*`, `/usr/local/lib`
  - `/etc/ld.so.cache`
  - Vulkan ICDs and layers: `/usr/share/vulkan`, `/usr/local/share/vulkan`, `/etc/vulkan`
  - Mesa `drirc`, glvnd, libinput quirks
  - `/sys`
  - `/run/udev`
- Everything else is denied: the rest of `/etc`, `/proc`, other `/dev` nodes, home directories, `/tmp`, `/var`.
- The seccomp denylist is unchanged. The udev monitor's netlink socket already exists, so the ban on new non-INET sockets does not affect hot-plug.
- `--lockdown=strict` and `--no-lockdown` work as in ADR-0040. Only the windowed `--mini-app` mode stays outside the lockdown.

**The policy lives in `penumbra_lockdown`.** It is knowledge about the host platform. `penumbrad` chooses it, and the shell and compositor do not depend on the lockdown crate. The compositor has it only as a dev-dependency for the test below.

Rejected alternatives:

- **Load the GPU driver before the lockdown.** Driver threads would then exist and the lockdown would be refused (`MultiThreaded`). With ABI-v8 Landlock `all_threads` this might become possible later.
- **Allow all of `/etc` or `/`.** That would expose `/etc/shadow`, SSH keys and user data to a compromised compositor.
- **A writable Mesa shader cache under the home directory.** It would open the home directory. Without it, shaders are recompiled at every start, which costs start-up time only.

## Consequences

**Positive**

- In `--kms` mode, a compromised compositor or runtime can only read driver files and device information, and can only write to GPU and input device nodes. It cannot read user files or `/etc`, `exec`, or use the other denied syscalls.
- Tests:
  - `penumbra_compositor/tests/kms_lockdown_render.rs` applies the policy in a child process, then loads the Vulkan driver (lavapipe in CI and WSL) and renders the store's UI. It also checks that `/etc/passwd`, `/proc/self/environ` and the home directory are denied. Swapping in the deny-all policy makes it fail.
  - `penumbra_lockdown` gains a scenario for the allowed and denied paths, and a pure test of the policy contents.
- `strace` of the child shows that the only denied accesses are:
  - the probes the test makes on purpose
  - Mesa's shader cache in the home directory
  - rayon's cgroup CPU probe (ADR-0040)
  - an EGL vendor directory, which has since been allowed.

**Negative / follow-up**

- The path list is verified with lavapipe only. Hardware drivers (radeonsi, anv, nouveau, NVIDIA's proprietary stack) may need more paths, such as firmware or vendor libraries outside `/usr/lib`. This must be checked on real hardware, which is tracked in `TODO.md`. Until then, if a driver fails to load, `--no-lockdown` is the escape hatch.
- Mesa's shader cache is not written, so shader compilation is repeated at every start.
- Hot-plugged input devices need `/sys` and `/run/udev` to stay readable. That exposes hardware inventory and udev properties to the process.
