# ADR-0091: TinyEMU (RISC-V) as the first emulator, built with Nix

- **Status:** Accepted
- **Date:** 2026-12-04
- **Related:** ADR-0046 (Nix builds), ADR-0048 (injected clock and entropy), ADR-0060 (hybrid sandboxing, proposed), ADR-0090 (emulator host ABI), `TODO.md` `feat/wasm-emulator-tier`

## Context

ADR-0090 fixed where an emulator runs and what it may reach, but bundled none, so the emulator tier could not boot anything. We need one real emulator to learn what the tier costs and whether its ABI is enough.

Because the emulator is a Wasm module, it cannot run guest machine code on the host CPU, whatever the architecture. The architecture still matters: a regular instruction set is cheaper to interpret, and only a guest of the host's architecture could share images with the microVM tier.

## Decision

- **We will port TinyEMU (RISC-V, 64-bit, MIT) first**, as an interpreter that speaks host ABI version 1 unchanged. It is small and its instruction set is cheap to interpret. This is for evaluating the tier.
- **TinyEMU is not vendored.** The flake fetches the 2019-12-21 release by hash and builds it with the wasi32 cross toolchain (`nix build .#tinyemu`). The repository holds only the front end, two small hook files appended to TinyEMU's sources and three one-line edits, in `emulators/tinyemu/`.
- **No WASI import survives.** The front end defines the WASI calls wasi-libc still references, and the build fails if any import is outside `penumbra_emu_v1`.
- **Virtual time is the instruction count.** There is no clock import. When the guest waits in WFI, the front end jumps to the next timer interrupt, so sleeping costs no wall time and a run is deterministic.
- **The front end defines its own image format** (boot loader, kernel, disk in memory, command line, scripted console input), packed by `pack.py`.
- **The demo guest is Bellard's prebuilt image** (bbl, Linux 4.15, BusyBox), fetched by hash at build time and not redistributed.
- **CI does not build or boot it.** As with the Firecracker tests, `crates/sandbox/penumbra_wasm/tests/tinyemu.rs` runs only when `PENUMBRA_TINYEMU_DIR` is set (`task emulator-test`).

Rejected alternatives:

- **container2wasm (Bochs for x86_64).** It would run existing x86_64 containers, but needs a WASI host, which ADR-0090 deferred, and x86 is expensive to emulate.
- **unkernel (AArch64).** Reported to be fast, but it needs a JavaScript host with JSPI and generates Wasm at run time. It is the next candidate to study.
- **Vendoring the TinyEMU sources.** About a hundred files to keep, for three one-line edits and three appended functions.

## Measurements

One run configuration on an AMD Ryzen 7 3700X under WSL2: a shell loop of 300,000 iterations, then 25 MiB through `dd | md5sum`, then power off.

| Execution | Time |
| :-- | :-- |
| TinyEMU as Wasm on this tier (release build, fuel and epoch checks on), 3 runs | 79.5 to 80.0 s in total, 7.19 billion guest instructions (about 90 million per second) |
| The same TinyEMU release, native, from nixpkgs (CPU time) | 58.3 s |
| BusyBox from nixpkgs directly on the host (x86_64) | about 0.5 s for the two workloads |

- Linux boot to power off, with the loop at 2,000 iterations and no sleep, took 1.2 s of wall time. Compiling the module took about 0.2 s.
- Wasm cost about 1.4 times the native emulator. Emulation itself cost more than a hundred times the direct run.
- Fuel consumed was identical across runs, about 108 units per guest instruction.
- The comparisons are rough: the native emulator was built with other compiler flags and uses the real clock, and the host ran a newer BusyBox for another architecture.

## Consequences

**Positive**

- The emulator tier boots a real Linux through the unchanged ABI, with deterministic runs.
- Wrapping the emulator in Wasm is a small part of its cost, so a faster emulator would pay off directly.

**Negative / follow-up**

- RISC-V images are not the images the x86_64 microVM tier runs, unlike what ADR-0060 intends.
- The guest cannot reach `guest_call` yet: it needs a device and a guest-side agent. Until then a guest has no effect on the OS.
- The demo guest is from 2018 and its build is not reproduced here.
- The upstream release has not changed since 2019, so fixes are ours to make.
- A guest that idles with a periodic timer runs until its fuel or wall-clock limit, and its console output is then lost (ADR-0090).
- Memory use was not measured.
