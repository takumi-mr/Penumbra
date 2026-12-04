# ADR-0094: Built-in bitmap text, with kernel-owned text in Secure Chrome

- **Status:** Accepted
- **Date:** 2026-12-04
- **Related:** [ADR-0011](0011-taffy-retained-layout-engine.md), [ADR-0019](0019-scene-ir-builder-with-spoof-rejection.md), [ADR-0026](0026-winit-surface-compositor-and-secure-chrome-input-routing.md), [ADR-0042](0042-drm-kms-output-and-libinput-physical-input.md)

## Context

The compositor draws only rounded quads, so the mini app showed unlabeled buttons. Its state (revision, tasks, the last action's result, key hints) was shown only in the window title. The full-screen KMS mode has no title, so that state was not visible there at all. The approval buttons in Secure Chrome (Layer 2) were also unlabeled.

`ViewNodeIr::label` already exists. However, the Layer 2 nodes and their labels are built by the domain's `project_view`, which is app code. Drawing those labels would let an app put its own words, such as a misleading "Cancel", on the approval screen. The `kernel:` id prefix check (ADR-0019) protects where a node goes, but not what text it shows.

## Decision

- **Text rendering:** we draw text with a built-in 5x7 bitmap font (`penumbra_scene::text`). Glyph pixels become quads, and horizontal runs are merged into one quad. The font has uppercase letters, digits and common marks; lowercase is drawn as uppercase, and other characters are blank. The boot screen uses the same font.
- **Layers 0 and 1:** the scene builder draws each button's `label`, centred and word-wrapped to two lines, on the button's own layer. On Layer 1 the text carries the hatch flag, like every other Layer 1 quad.
- **Layer 2:** the scene builder never draws a Layer 2 node's `label`. It draws only fixed text that the kernel owns, chosen by node id (`secure_chrome_text`): `APPROVE [Y]`, `REJECT [N]`, and a warning line on the gate. Unknown `kernel:` ids get no text.
- **Status line:** a one-line status bar at the bottom of Layer 0 (`SceneFrame::add_status_line`, set through `GpuCompositor::set_status_line`). It is not drawn while Secure Chrome awaits approval, so text that comes from the app does not sit next to the approval gate. A change to the line alone triggers a redraw.
- **Button width:** buttons are now 192 px wide instead of 160 px, so that the demo's labels fit in two lines of 15 characters.

Rejected alternatives:

- **A font rasterizer** (for example `fontdue` or `ab_glyph`) and a glyph-atlas texture: this needs a new dependency, a texture and a second pipeline. It is worth doing for real typography later, not for a first readable UI.
- **Drawing the domain's Layer 2 labels:** it lets an app control the words on the approval screen.
- **A separate kernel-only label field on `ViewNodeIr`:** it changes a core type and every domain, while the kernel can choose the text from the reserved id alone.

## Consequences

- Buttons, the approval screen and the status are readable in both window and KMS modes, with no new dependency and no shader change.
- The text is coarse and fixed at 2 px per glyph pixel. It ignores DPI scaling and cannot show non-Latin text. A proper text renderer is still future work.
- Each character costs several quads. That is fine at mini-app scale, but not for large amounts of text.
- Adding a new Secure Chrome element means adding its text to `secure_chrome_text`; a domain cannot add the text itself.
