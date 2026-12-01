# ADR-0046: Headless PID 1 image built with Nix and verified in QEMU

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0012 (Milestone 3), ADR-0040 (syscall lockdown), ADR-0042 (KMS mode), `architecture_docs_part4.md` Milestone 3, `TODO.md` `feat/buildroot-image`

## Context

Milestone 3 boots `penumbrad` directly as `init` (PID 1) on a minimal Linux kernel. The TODO left the choice between Buildroot and NixOS open.

Running as PID 1 adds duties a normal process does not have:

- It must mount `/proc`, `/sys` and `/dev`. The lockdown needs `/proc` for its thread check, and seccomp denies `mount`.
- It must never exit, because the kernel panics if PID 1 does. Instead it has to power the machine off, but the seccomp denylist denies `reboot`.

The initramfs is simplest with a static binary. However, `penumbrad` linked the C libraries `libinput` and `libudev` for its KMS mode (ADR-0042), which a static musl build cannot link.

## Decision

**Pure Nix flake** (`flake.nix`). nixpkgs is pinned to a `nixos-26.11` commit from 2026-11-16, which has rustc 1.99.1, Linux 6.12.117 and QEMU 11.1.2. Every artifact is a derivation:

- `penumbrad`: `pkgsStatic.rustPlatform.buildRustPackage` with `-p penumbrad --no-default-features`, giving a static musl binary.
- `kernel`: Linux 6.12 built from `make tinyconfig` plus `os/kernel/penumbra.config`. The fragment enables:
  - the serial console
  - initramfs and devtmpfs/proc/sysfs/tmpfs
  - the syscalls tokio and wasmtime need
  - inet and unix sockets
  - seccomp filters and Landlock
  - ACPI power-off and virtio-rng.

  The build fails if `olddefconfig` silently drops any enabled option.
- `initramfs`: the kernel's own `gen_init_cpio` creates `/dev/console`, `/dev/null` and the mount points without root, and places `penumbrad` as `/init`.
- `image` (the default package) and `apps.default` (`nix run .` boots it in QEMU).
- `checks.boot`: boots the image in QEMU with `--lockdown=strict --dev-attestation`, passed after `--` on the kernel command line. It uses KVM when available and TCG otherwise. It requires these markers in the serial log:
  - strict lockdown with seccomp enforced and Landlock enforced
  - the refused unsigned approval and the completed effect
  - the demo's final line
  - the PID 1 power-off message and the kernel's `reboot: Power down`.

**PID 1 in `penumbrad`** (`src/init.rs`).

- If the process ID is 1, it mounts `proc`, `sysfs` and `devtmpfs` (with `nosuid`, `nodev`, `noexec` where possible) before the lockdown.
- After the run, successful or not, it prints the outcome, syncs and powers off. If power-off fails, it parks forever.
- Startup errors that used to `exit(2)` go through `fatal()`, which powers off when running as PID 1.

**Power-off in the lockdown.** `LockdownPolicy` gains `allow_power_off` (`with_power_off()`), and `penumbrad` sets it only as PID 1.

- With it, seccomp allows `reboot` only for `LINUX_REBOOT_CMD_POWER_OFF`. Restart, kexec and other commands stay denied.
- Without it, `reboot` is denied as before.
- This changes the ADR-0040 denylist for PID 1 only.

**Static build features.**

- `penumbrad` gets a `shell` feature (default on) for `--mini-app` and `--kms`.
- `penumbra_hal` gets a `kms` feature (default on) for DRM/KMS and libinput. `penumbrad` depends on the HAL without default features, and the shell enables `kms`.
- `--no-default-features` gives a headless binary with no C libraries and no GPU stack. `--mini-app` and `--kms` then report that the feature is missing.

**Musl portability fix.** The seccomp ioctl rule assumed glibc's `libc::Ioctl` type (`c_ulong`). musl uses `c_int`, so the request is now converted through `u32` (the comparison is 32-bit).

**CI and tooling.**

- A new workflow, `OS Image`, runs `nix build .#checks.x86_64-linux.boot` on pull requests (except docs-only) and on `main`. It installs Nix with `cachix/install-nix-action`, pinned by commit SHA to v31.11.5.
- The Clippy job also lints `penumbrad --no-default-features`.
- New Taskfile tasks: `task os-image` and `task os-boot`.
- Whether `OS Image` becomes a required check is a branch-protection decision left to the maintainer.

Rejected alternatives:

- **Buildroot**, either alone or inside a `buildFHSEnv` from the flake. It downloads sources while building, so it cannot run as a pure derivation or use the binary cache. Its host tools are also not pinned unless wrapped in an FHS environment.
- **A distribution kernel with a hand-made initramfs.** Fast, but the kernel is neither minimal nor reproducible from this repository.
- **Exit PID 1 with `panic=-1` and let QEMU stop.** It works in a VM but leaves real machines with a kernel panic as their shutdown path.
- **A dynamically linked glibc `penumbrad` plus its libraries in the initramfs.** It needs a matching sysroot, and it pulls in libinput and the GPU stack that the headless image does not use.

## Consequences

**Positive**

- `nix build .#checks.x86_64-linux.boot` builds the kernel, the static binary and the initramfs from source and boots them, in about 3 minutes for the kernel and 2 minutes for the rest on a 16-thread WSL2 host.
- The serial log shows Landlock initialized by the minimal kernel, `penumbrad` running as `/init` under strict lockdown, the full demo (including Wasm JIT and a signed approval), and the power-off.
- Booting an image built without the power-off allowance shows `reboot` refused with `EPERM` and the VM left running. So the gate is enforced by the real kernel, and the check would catch its loss.
- The static build exposed and fixed a glibc-only assumption in the lockdown crate.

**Negative / follow-up**

- Only the headless boot demo runs as PID 1, and only on x86_64. Still open:
  - the KMS compositor as PID 1 (virtio-gpu, Mesa, libinput, glibc)
  - aarch64 images
  - real-hardware boot
  - an `init` mode that keeps serving (MCP or sync) instead of powering off
- Landlock reports `PartiallyEnforced` on 6.12 (ABI 6 against the crate's newest), which strict mode accepts.
- The seccomp allowlist planned in ADR-0040 can now be derived in this image, but is not done here.
- CI rebuilds everything on each run (no binary cache for our derivations), which adds several minutes to pull requests.
- Nix is now needed to build the image locally. The Rust workspace itself does not need it.
