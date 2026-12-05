# TinyEMU on the emulator tier

[TinyEMU](https://bellard.org/tinyemu/) (RISC-V, MIT) built as a Wasm module for Penumbra's emulator ABI ([ADR-0090](../../docs/adr/0090-emulator-tier-hosting-an-external-wasm-emulator.md), [ADR-0091](../../docs/adr/0091-tinyemu-as-the-first-emulator.md), [ADR-0102](../../docs/adr/0102-shared-image-manifest-read-through-a-storage-capability.md)). ADR-0091 has the measurements.

## Build and test

Needs Nix on x86_64 Linux. The guest agent also needs `rustup target add riscv64gc-unknown-linux-musl`.

```sh
task emulator        # result-tinyemu/: tinyemu.wasm and an image store with linux.json
task emulator-agent  # target/tinyemu/: the same, plus manifests that run the guest agent
task emulator-test   # boots Linux on the emulator tier and lets the guest edit the VFS
```

The `Emulator Boot (TinyEMU)` CI job runs `task emulator-test` ([ADR-0093](../../docs/adr/0093-boot-the-emulator-tier-in-ci.md)).

## Files

| File                           | Contents                                                                    |
| :----------------------------- | :-------------------------------------------------------------------------- |
| `default.nix`                  | Fetches TinyEMU and the demo guest by hash, builds the module and the demo. |
| `penumbra_emu.c`               | The front end: image loading, console, disks, main loop, WASI stubs.        |
| `cpu_hook.c`, `machine_hook.c` | Appended to TinyEMU's sources to reach private state (virtual time).        |
| `penumbra_hooks.h`             | Declarations of those hooks.                                                |
| `penumbra_clock.c`             | The clock console, `/dev/hvc2` in the guest.                                |
| `penumbra_channel.c`           | The guest ABI channel, `/dev/hvc1` in the guest.                            |
| `agent_image.py`               | Puts the guest agent into the demo disk and writes manifests that run it.   |
| `manifest.py`                  | Writes the manifest of a demo guest.                                        |

## Reaching the OS from the guest

The guest ABI is carried over a second console, `/dev/hvc1` ([ADR-0092](../../docs/adr/0092-guest-abi-channel-for-the-emulated-guest.md)). The guest agent speaks it:

```sh
penumbra_guest_agent --channel /dev/hvc1 uppercase
```

It pulls the VFS into `/work`, runs the tool and pushes the changes, which land in a `ShadowBranch` under the session's capability. Bytes on the device that are not a frame end the run.

## Time and random numbers

The guest starts in 1970. The agent can set its clock to the host's, which it reads from a third console, `/dev/hvc2` ([ADR-0103](../../docs/adr/0103-give-the-emulated-guest-the-clock-but-no-entropy.md)):

```sh
penumbra_guest_agent --channel /dev/hvc1 --clock /dev/hvc2 uppercase
```

**Random numbers in the guest are predictable.** The emulator has no entropy source and the machine boots the same way every time. Do not generate keys, tokens or nonces there.

## Your own image

An image is a manifest and the files it names, all in one directory (the image store, `--vm-images` of `penumbrad`):

```json
{
  "arch": "riscv64",
  "firmware": "bbl64.bin",
  "kernel": "kernel-riscv64.bin",
  "rootfs": "root-riscv64.bin",
  "boot_args": "console=hvc0 root=/dev/vda rw",
  "memory_mib": 128,
  "console_script": { "after": "~ # ", "input": "uname -a\npoweroff -f\n" }
}
```

This emulator takes 32 to 512 MiB of RAM, one CPU, up to four disks (`rootfs`, then `extra_disks`) and no `initrd`. Disks are read from the store as the guest asks for them; what the guest writes stays in memory and is lost at the end. `console_script.input` is typed into the console once `after` has appeared. The run ends when the guest powers off, so end the input with `poweroff -f` (the demo's BusyBox ignores a plain `poweroff`).

The demo guest contains GPL software and is only downloaded, never redistributed.
