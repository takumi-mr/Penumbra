# TinyEMU on the emulator tier

[TinyEMU](https://bellard.org/tinyemu/) (RISC-V, MIT) built as a Wasm module for Penumbra's emulator ABI ([ADR-0090](../../docs/adr/0090-emulator-tier-hosting-an-external-wasm-emulator.md), [ADR-0091](../../docs/adr/0091-tinyemu-as-the-first-emulator.md)). The ADR has the measurements.

## Build and test

Needs Nix on x86_64 Linux. The guest agent also needs `rustup target add riscv64gc-unknown-linux-musl`.

```sh
task emulator        # result-tinyemu/{tinyemu.wasm,linux.img}
task emulator-agent  # target/tinyemu/: the same, plus images that run the guest agent
task emulator-test   # boots Linux on the emulator tier and lets the guest edit the VFS
```

The `Emulator Boot (TinyEMU)` CI job runs `task emulator-test` ([ADR-0093](../../docs/adr/0093-boot-the-emulator-tier-in-ci.md)).

## Files

| File                           | Contents                                                                      |
| :----------------------------- | :---------------------------------------------------------------------------- |
| `default.nix`                  | Fetches TinyEMU and the demo guest by hash, builds the module and the image.  |
| `penumbra_emu.c`               | The front end: image loading, console, disk in memory, main loop, WASI stubs. |
| `cpu_hook.c`, `machine_hook.c` | Appended to TinyEMU's sources to reach private state (virtual time).          |
| `penumbra_hooks.h`             | Declarations of those hooks.                                                  |
| `penumbra_channel.c`           | The guest ABI channel, `/dev/hvc1` in the guest.                              |
| `agent_image.py`               | Puts the guest agent into the demo disk and packs images that run it.         |
| `pack.py`                      | Packs a boot loader, kernel and disk into an image.                           |

## Reaching the OS from the guest

The guest ABI is carried over a second console, `/dev/hvc1` ([ADR-0092](../../docs/adr/0092-guest-abi-channel-for-the-emulated-guest.md)). The guest agent speaks it:

```sh
penumbra_guest_agent --channel /dev/hvc1 uppercase
```

It pulls the VFS into `/work`, runs the tool and pushes the changes, which land in a `ShadowBranch` under the session's capability. Bytes on the device that are not a frame end the run.

## Your own image

```sh
python3 emulators/tinyemu/pack.py --bios bbl64.bin --kernel kernel-riscv64.bin \
  --rootfs root-riscv64.bin --expect '~ # ' --input commands.txt --output linux.img
```

`--input` is typed into the console once `--expect` has appeared. The run ends when the guest powers off, so end the input with `poweroff -f` (the demo's BusyBox ignores a plain `poweroff`).

The demo guest contains GPL software and is only downloaded, never redistributed.
