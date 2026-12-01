# ADR-0056: Display and input as device capabilities, with physical input read through evdev

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0042 (DRM/KMS output and libinput input), ADR-0043 (KMS-session lockdown), ADR-0047 (OS system ABI), ADR-0055 (`penumbra_sys_abi` and its host backend)

## Context

ADR-0055 left device acquisition in the host backend as `NotSupported`. `DeviceHal::acquire_*` returned only a handle, and the ABI had no way to draw to it or read from it. The shell's KMS mode called `KmsDisplay` and `LibinputSource` directly, so the screen and the root of `Origin::Human` were not capabilities.

Two facts stopped libinput from becoming a capability on the host:

- `input::Libinput` holds a raw pointer and an `Rc`, so it is neither `Send` nor `Sync`. It cannot live in the thread-shared `HostPlatform`, and making it so needs `unsafe impl Send`.
- libinput's udev hotplug monitor uses a netlink socket, which the seccomp policy denies. That is why ADR-0043 opens it on the main thread before the lockdown.

## Decision

- **Typed device operations in `DeviceHal`** (instead of a message protocol to a driver endpoint):
  - `display_info(surface) -> DisplayInfo { width, height, refresh_hz, name }`;
  - `present(surface, rgba, width, height)`, where the RGBA8 buffer must be exactly `width * height * 4` bytes;
  - `poll_input(reader, timeout) -> Vec<InputEvent>`.

  A frame of several megabytes passes straight through. A microkernel backend hides its driver IPC behind the same calls.
- **Input event types move into the ABI.** `InputEvent`, `KeyCode` and `PointerButton` are now defined in `penumbra_sys_abi::input` (no_std + alloc). `penumbra_hal::input` re-exports them, so existing callers are unchanged.
- **Acquisition and rights.**
  - A device capability is created only by the root of trust: `penumbrad` on the host, the root task on a microkernel. The host API for this is `HostPlatform::grant_display` / `grant_input`, which is not part of the ABI.
  - A display device starts with read, write and grant. An input device starts with read and grant; it never has write.
  - `acquire_display_surface` needs `write` on the device, and `acquire_input_device` needs `read`.
  - Acquisition is exclusive. While any handle to the surface or reader is open, including attenuated copies, acquiring again returns `WouldBlock`. Closing them all releases the device.
  - `display_info` needs `read` on the surface, `present` needs `write`, and `poll_input` needs `read` on the reader.
  - Device capabilities can be delegated over channels like any other handle (ADR-0055).
- **Conformance.** `conformance::display(platform, cap)` and `conformance::input(platform, cap, inject, expected)` check this contract for any backend. The test supplies the device; input tests also supply a way to inject events.
- **Host implementations.**
  - `display::DisplayOutput` is implemented by `KmsDisplay` and by `MemoryDisplay`, which records frames for tests and headless use.
  - `input::InputSource` is implemented by `EvdevSource` and by `ScriptedInput`, which is fed through a handle for tests.
- **Input moves from libinput to pure-Rust evdev** (`evdev` 0.13.2, already in the lock file as a test dependency).
  - `EvdevSource` reads `/dev/input/event*` directly and needs no udev or netlink, so it is `Send` and can live in `HostPlatform`.
  - Hotplug: it rescans `/dev/input` every second. A device that fails to read (for example `ENODEV`) is reported as `DeviceRemoved`.
  - Translation:
    - events are grouped per `SYN_REPORT`, and within a frame, motion is emitted before buttons and keys so a click lands where the pointer moved;
    - absolute X/Y axes are normalized to `0..=1` from their reported range;
    - key repeats (value 2) are dropped;
    - `SYN_DROPPED` is handled by evdev's synced stream.
  - `open_paths` refuses paths outside `/dev/input`, keeping libinput's opener rule.
  - The `input` crate (libinput) and `libc` leave `penumbra_hal`, and the `kms` feature no longer needs any C library. CI stops installing `libinput-dev` and `libudev-dev`.
  - The KMS lockdown policy drops `/usr/share/libinput` and `/etc/libinput`. `/run/udev` stays readable, because GPU drivers may read the udev database.
- **The shell's KMS mode uses capabilities.**
  - `KmsDevices::open` opens `KmsDisplay` and `EvdevSource` before the lockdown, as ADR-0043 requires.
  - It grants them to a `HostPlatform` and acquires a surface and an input reader.
  - The event loop draws only through `present` and reads input only through `poll_input`.
  - `--seat` is replaced by `--input-device <path>`, which may be repeated; without it, every device in `/dev/input` is read.
  - Dropping the devices releases the display, which restores the console.

Rejected alternatives:

- **Driver endpoints spoken to over IPC messages.** Frames do not fit the 64 KiB message limit, so presenting would mean copying through shared memory a byte at a time on the host (ADR-0055).
- **Keeping libinput in a separate, thread-confined `HostDevices` type.** Then `HostPlatform` would no longer implement all four traits (`OsPlatform`), and the netlink and main-thread constraints would stay.
- **Making only the display a capability for now.** That leaves the root of `Origin::Human` outside the capability model, which is the main reason for this work.

## Consequences

**Positive**

- The screen and physical input are capabilities: exclusive, with rights, and delegable. The shell can no longer touch the devices except through handles it was given.
- The conformance suite runs against the host backend:
  - in-memory display and scripted input;
  - a real uinput device read through evdev.

  It covers exclusivity, rights, wrong handle kinds, frame-size checks, delegation over a channel, and release.
- evdev tests use a uinput mouse and keyboard to check:
  - exact translation (motion, button, key; repeats dropped; order);
  - hotplug (added and removed);
  - refusal of paths outside `/dev/input`.

  CI already grants `/dev/uinput`; locally they ran as root in WSL.
- Mutation checks: removing the exclusive-lease check, or the `write` check in `present`, fails the conformance tests.
- `penumbra_hal` and the KMS build need no C libraries (no libinput, libudev or `libc`).

**Negative**

- Without libinput, there is no pointer acceleration, touchpad gesture handling, palm rejection, button debouncing or quirk database. Pointer motion is the device's raw counts.
- Hotplug is detected by polling, so a new device can take up to a second to appear.
- `--seat` is gone. Multi-seat setups need explicit `--input-device` paths until seat management (logind / seatd) is added.
- The KMS changes and the real-hardware run are still covered only by `chore/kms-hardware-check`. The CI tests use the in-memory display and uinput.
