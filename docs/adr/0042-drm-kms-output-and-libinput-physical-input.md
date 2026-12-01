# ADR-0042: DRM/KMS output by CPU copy and libinput physical input in the HAL

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0012 (Milestone 3), ADR-0013 (`unsafe` forbidden), ADR-0017 / ADR-0023 (wgpu compositor), ADR-0026 (winit shell, Secure Chrome input routing), ADR-0040 (syscall lockdown), ADR-0041 (`penumbra_hal`), `architecture_docs_part4.md` Milestone 3, `TODO.md` `feat/drm-kms-backend`

## Context

Milestone 3 removes X11 and Wayland. The compositor must drive the display directly through DRM/KMS, and physical input must reach the store as `Origin::Human` without a window system. Until now the shell only ran in a `winit` window.

Constraints:

- `wgpu` 24 has no DRM surface target. Every way to make wgpu render straight into a KMS framebuffer needs `unsafe`: raw surface handles, Vulkan `VK_EXT_acquire_drm_display`, or importing a GBM / dma-buf allocation. `unsafe` is forbidden (ADR-0013).
- The compositor can already render off-screen and read the RGBA8 frame back (ADR-0023).
- Physical input is the only source the system may treat as a human. AI agents and Wasm guests must not be able to synthesize it.
- Hardware access belongs in `penumbra_hal` (ADR-0041).

## Decision

**Display: render off-screen, copy to a KMS dumb buffer, flip.**

- `penumbra_hal::display::KmsDisplay` (Linux) is built on the `drm` crate (Smithay, safe API).
- At start-up it:
  - opens `/dev/dri/cardN` and becomes DRM master
  - picks the first connected connector and its preferred mode, plus a compatible CRTC
  - allocates two XRGB8888 dumb buffers.
- `present()` waits for the previous page flip (vblank), converts the RGBA8 frame into the back buffer (`write_xrgb8888`, a pure function) and requests a page flip.
- When dropped, it restores the console's CRTC and releases master.
- The shell draws a software cursor into the copied frame, so no cursor plane is needed and every driver works.
- The compositor is unchanged and stays device-independent.

**Input: libinput now, evdev later, behind one trait.**

- `penumbra_hal::input` defines a backend-neutral `InputEvent`:
  - relative and normalised absolute pointer motion
  - buttons
  - evdev key codes
  - device added and removed.
- It also defines an `InputSource` trait.
- `LibinputSource` (Linux, `input` crate) opens a udev seat (`seat0`, with hot-plug) or explicit device paths. Its open callback refuses anything outside `/dev/input/`.
- libinput gives the same pointer acceleration, touchpad handling and debouncing as Weston and wlroots.
- We plan to replace it step by step with a pure-Rust `evdev` backend behind the same trait. `evdev` is already used to create uinput test devices.

**Shell.**

- `penumbra_shell::input` holds pure, device-independent logic:
  - `PhysicalInputRouter` tracks the pointer inside the screen and turns events into clicks, keys and cursor moves.
  - `key_command` maps keys (Q, A, P, Y/Enter, N/Esc) to mini-app commands. The `winit` window uses the same function, so both front-ends behave identically.
- `penumbra_shell::kms::run_mini_app_kms` runs the loop:
  1. Render when the store changed.
  2. Present with the cursor.
  3. Poll input for up to 16 ms.
  4. Route clicks through the existing `handle_pointer_click` (Secure Chrome hit-testing) and keys through `execute_command`. Both apply as `Origin::Human`.
- `penumbrad --kms [--kms-card <path>] [--seat <name>]` starts it. The shell may now depend on `penumbra_hal`; the compositor still may not (`check-core-purity.sh`).

**Build and CI.**

- On Linux, the workspace now needs the C libraries `libinput` and `libudev` (`libinput-dev libudev-dev`). The Clippy, Test and Miri jobs install them.
- The Test job also loads `uinput` and makes `/dev/uinput` and new `event*` nodes accessible, so the libinput test can create a virtual mouse and keyboard and read them back through the real kernel and libinput path.
- New dependencies: `drm` 0.15, `input` 0.10 (pulls in `input-sys` and `udev`), and `evdev` 0.13 as a Linux dev-dependency.

Rejected alternatives:

- **wgpu DRM surface or GBM / dma-buf zero copy.** Needs `unsafe`. Revisit with a dedicated ADR if the CPU copy becomes the bottleneck.
- **Hardware cursor plane.** Not available on every driver and adds a second buffer path. The CPU copy makes a software cursor free.
- **evdev only, right now.** It would mean writing pointer acceleration, touchpad gestures and debouncing ourselves. Deferred, but planned.
- **Running under a Wayland compositor with a fullscreen window.** That keeps the window system that Milestone 3 removes.

## Consequences

**Positive**

- `penumbrad --kms` shows the 3-layer UI full screen on a bare Linux console, and Secure Chrome approvals can be made with a physical mouse or keyboard.
- Only events read from `/dev/input` reach the shell as human input in this mode.
- The pure parts are tested on every platform, including under Miri where possible: pixel conversion, pointer routing, key mapping and cursor drawing.
- The kernel → libinput → `InputEvent` path is tested with uinput devices on Linux CI.

**Negative / follow-up**

- Every frame costs a GPU readback plus a CPU copy: about 8 MB per frame at 1080p. That is fine for this UI, but not for video or large animations.
- KMS output cannot be tested in CI or WSL (no DRM device and no `vkms`). `tests/kms_display.rs` runs only when `PENUMBRA_TEST_KMS_CARD` is set, on real hardware from a text console as root.
- There is no session management (logind / seatd): `penumbrad` must be the DRM master and needs root. VT switching is not handled. The console still receives the typed keys, because the VT is not switched to graphics mode or muted (`KDSETMODE` / `KDSKBMODE` need raw `ioctl`). This should be addressed with seat management or in the PID 1 image.
- A process that can write `/dev/uinput` (root) can inject "physical" events. Hardening, such as ignoring virtual devices, is future work.
- `--kms` is not yet covered by the syscall lockdown (ADR-0040). A follow-up adds a KMS policy that allows `/dev/dri`, `/dev/input` and the GPU driver files.
- Linux developers need `libinput-dev` and `libudev-dev` to build the workspace until the evdev backend replaces libinput.
