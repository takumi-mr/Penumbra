# ADR-0092: Reach the guest ABI from the emulated Linux over a second virtio console

- **Status:** Accepted
- **Date:** 2026-12-04
- **Related:** ADR-0066, ADR-0068, ADR-0090, ADR-0091

## Context

ADR-0091 booted Linux on the emulator tier, but nothing inside that Linux could reach `guest_call`: the guest could run commands and not affect the OS. The microVM tier reaches the guest ABI over `virtio-vsock` (ADR-0067) with a guest agent that syncs a VFS working copy (ADR-0068). TinyEMU has no vsock device, and the demo guest is a prebuilt Linux 4.15 whose drivers cannot be changed.

## Decision

- **The channel is a second virtio console, `/dev/hvc1` in the guest.** The front end adds it to TinyEMU's machine (one more line edit in its sources, after the block devices, before the device tree is built). The stock `virtio_console` driver serves it, so the guest needs no new kernel code.
- **It carries the frames of ADR-0066 unchanged**: a little-endian `u32` length and one wire message, as over vsock. The front end passes a complete request to `guest_call` and returns the reply as one frame. The emulator ABI (ADR-0090) does not change.
- **One request is outstanding at a time, and a protocol violation ends the run** (status 4): a length of zero or above the 4 MiB message limit, or a second request before the first reply was delivered. A byte stream with no known frame boundary cannot be resynchronised safely.
- **The guest agent is reused.** `penumbra_guest_agent --channel <device> <tool>...` puts the device in raw mode, runs the same pull, tool, push cycle as in a microVM, and exits with a status instead of restarting the machine. It refuses a working copy that is not empty.
- **The agent is built with Cargo for `riscv64gc-unknown-linux-musl`** (a `rustup` target, linked statically with `rust-lld`), as the microVM agent is. `agent_image.py` grows the demo root file system and copies the agent into it.

Rejected alternatives:

- **A virtio block device as a mailbox.** It needs unbuffered, sector-aligned I/O and a polling convention for what is a stream.
- **A network connection.** The tier has no network device, and egress must go through the L7 gateway.
- **A 9p file system backed by the front end.** TinyEMU supports it, but it would mean a second protocol on top of the guest ABI.
- **A new virtio device and kernel driver (or vsock).** It requires building the guest kernel, which this repository does not do yet.
- **Building the agent with Nix's cross toolchain.** At the pinned nixpkgs it builds `rustc` for the target from source.

## Consequences

- A tool running in the emulated Linux can change the host's VFS. Every change is a checked guest ABI call and lands in a `ShadowBranch`; the token stays on the host. Reading and writing a 96 KiB binary file works, and the boot-to-power-off run takes about 1 s.
- As in a microVM, every process in the guest that can open the channel acts under the session's one capability. The device is accessible to the guest's root.
- An agent killed in the middle of a frame leaves the channel out of step; the next request is then misread and the run ends.
- The session's `VfsHandle` is still refused: what the guest can reach is decided by the token alone, and mount prefixes or read-only attachment are not enforced by this tier.
- Building the agent images needs the `riscv64gc-unknown-linux-musl` target installed, so the emulator tests need more than Nix, and CI still runs none of them.
- Programs other than the agent have no client for the channel.
