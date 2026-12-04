# TinyEMU on the emulator tier

[TinyEMU](https://bellard.org/tinyemu/) (RISC-V, MIT) built as a Wasm module for Penumbra's emulator ABI ([ADR-0090](../../docs/adr/0090-emulator-tier-hosting-an-external-wasm-emulator.md), [ADR-0091](../../docs/adr/0091-tinyemu-as-the-first-emulator.md)). The ADR has the measurements.

## Build and test

Needs Nix on x86_64 Linux.

```sh
task emulator       # result-tinyemu/{tinyemu.wasm,linux.img}
task emulator-test  # boots Linux on the emulator tier
```

## Files

| File                           | Contents                                                                      |
| :----------------------------- | :---------------------------------------------------------------------------- |
| `default.nix`                  | Fetches TinyEMU and the demo guest by hash, builds the module and the image.  |
| `penumbra_emu.c`               | The front end: image loading, console, disk in memory, main loop, WASI stubs. |
| `cpu_hook.c`, `machine_hook.c` | Appended to TinyEMU's sources to reach private state (virtual time).          |
| `penumbra_hooks.h`             | Declarations of those hooks.                                                  |
| `pack.py`                      | Packs a boot loader, kernel and disk into an image.                           |

## Your own image

```sh
python3 emulators/tinyemu/pack.py --bios bbl64.bin --kernel kernel-riscv64.bin \
  --rootfs root-riscv64.bin --expect '~ # ' --input commands.txt --output linux.img
```

`--input` is typed into the console once `--expect` has appeared. The run ends when the guest powers off, so end the input with `poweroff -f` (the demo's BusyBox ignores a plain `poweroff`).

The demo guest contains GPL software and is only downloaded, never redistributed.
