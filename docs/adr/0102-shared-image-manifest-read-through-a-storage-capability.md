# ADR-0102: One image manifest for the native tiers, read through an image storage capability

- **Status:** Accepted
- **Date:** 2026-12-05
- **Related:** ADR-0047 / ADR-0049 (platform boundary, storage capability), ADR-0060 (hybrid sandboxing, proposed), ADR-0067 (microVM tier), ADR-0090 (emulator host ABI; this replaces its version 1), ADR-0091 (TinyEMU; this replaces its image format), ADR-0092

## Context

The microVM tier takes a JSON manifest that names a kernel and disks in an image store (ADR-0067). The emulator tier took one blob in a format of TinyEMU's front end (ADR-0091), which the host held in memory and passed through. The two tiers described the same things in different ways, a packer was needed for one of them, and disks had to fit in memory twice. `TreeStorage` (ADR-0049) cannot serve images: it loads whole trees and files of at most 1 MiB.

## Decision

- **One manifest, `penumbra_sandbox::ImageManifest`,** is what the bytes of `ImageFormat::DiskImage` are on both tiers. It gains `arch`, `firmware` and `console_script`. What holds everywhere (plain file names, a root disk or an initrd, bounds on the machine) is checked when it is parsed; unknown fields are refused. A tier refuses what it cannot do instead of ignoring it: the microVM tier refuses firmware, a console script and any architecture but the host's.
- **Image files are reached through a capability,** `penumbra_capability::storage::{ImageStorage, ImageFile}`: open a plain name, then read at an offset. It is read-only and has no size limit. `penumbra_hal::storage::HostImageStorage` serves one directory and follows no symbolic link.
- **The microVM tier keeps passing host paths** to its VMM, which is an external process and opens the files itself (ADR-0067).
- **Emulator ABI version 2** replaces version 1. `image_size` and `image_read` give way to `memory_mib`, `part_size` and `part_read`, which name a part of the image (architecture, firmware, kernel, initrd, a disk by index, kernel command line, console script). The host parses the manifest, so an emulator needs no JSON parser. Version 1 modules are refused when loaded; the only one was ours.
- **The TinyEMU front end reads disks on demand** and keeps only the 64 KiB chunks the guest has written. It accepts up to four disks and no initrd, and refuses an `arch` other than `riscv64`. Its packed format and `pack.py` are removed; the demo build output is an image store.
- **`penumbrad` gives the emulator tier the same `--vm-images` directory** as the microVM tier. Without it the tier is unavailable.

Rejected alternatives:

- **Keeping ABI version 1 and assembling TinyEMU's format on the host.** The host would be tied to one emulator's format, and disks would still be copied whole.
- **Passing the manifest to the emulator.** Every emulator would need to parse JSON and to be trusted with name checks that the host can make once.
- **Extending `TreeStorage` with ranged reads.** It is a read-write capability over trees chosen by the caller; images need less authority.

## Consequences

- An image directory can describe guests for either tier. The code in it is still for one architecture: the same files do not run on both tiers unless the host is RISC-V.
- A disk's size is no longer bounded by the emulator's memory, only what the guest writes is. Reading it costs host calls, which are not metered by fuel; each is bounded by the emulator's memory and the wall-clock limit applies between them.
- A file that changes while a session runs is seen changed. The image store is the deployment's and is not checked by hash.
- `penumbrad` does not run emulator images yet. Doing so under the syscall lockdown needs the image directory to stay readable, or the files to be opened before it.
- `--emulator-module` alone no longer makes the tier available.
