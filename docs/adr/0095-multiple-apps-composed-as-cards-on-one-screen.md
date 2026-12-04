# ADR-0095: Multiple apps on one screen, composed as cards from their view trees

- **Status:** Accepted
- **Date:** 2026-12-04
- **Related:** [ADR-0019](0019-scene-ir-builder-with-spoof-rejection.md), [ADR-0026](0026-winit-surface-compositor-and-secure-chrome-input-routing.md), [ADR-0063](0063-state-centric-spatial-compositor-main-screen.md), [ADR-0094](0094-bitmap-text-and-kernel-owned-secure-chrome-text.md)

## Context

The shell ran one mini app with one store, and the compositor drew one domain's `ViewNodeIr`. To run several apps at once, three things need deciding:

- how the apps share the screen;
- how input finds the right app;
- who owns the approval screen when any app may ask for approval.

Three meanings of "multi-process" were considered:

- **(A) Several apps on one screen**, each isolated by its own store and capabilities.
- **(B) App logic and UI running inside sandboxes.**
- **(C) Splitting `penumbrad` into several OS processes.**

This ADR covers A. B is left as a TODO.

C is deferred to Milestone 5, for two reasons:

- On the current Linux host, rights on handles that cross processes are only advisory (ADR-0057).
- The lockdown denies `exec`.

## Decision

- **Apps hand over view trees, never pixels.** Each app provides its `ViewNodeIr` as an `AppFrame`. `penumbra_scene::workspace::compose_workspace` puts each app's tree into a card (`AppCard`) under a `Desktop` root, and the compositor draws it.
  - The `enabled` flag of the card marks the focused app.
  - Cards share the width equally, in a row.
  - This keeps Dual Projection and the Secure Chrome rules in one place.
- **Node ids move into a per-app namespace.** An id becomes `app:<id>/<original>`. A `shadow:` prefix stays in front, so the scene builder still pairs a Layer 1 node with its Layer 0 node. `split_node_id` reverses the mapping, and input is routed through it.
  - App ids are 1–32 characters of lowercase letters, digits and `-`.
  - Duplicate app ids are refused.
- **Apps cannot bring their own Secure Chrome.** The composer drops whole subtrees for any app node that:
  - is on Layer 2;
  - has an id that starts with `kernel:`;
  - is of a kernel kind (`SecureChromeApprovalGate`, `KernelButton`).

  When any app awaits approval, the composer itself builds one approval gate, as kernel nodes, last in the tree.
- **The first app awaiting approval owns the gate** (`approval_owner`, in app order).
  - While it waits, only the gate takes input.
  - Clicks and `Y` / `N` go to the owner, and every other input is reported as blocked.
  - The gate also names the owner (`REQUESTED BY <title>`). The title comes from whoever registers the app (the workspace), never from the app's view tree, so it is kernel-owned text in the sense of ADR-0094.
- **Input otherwise follows the pointer and the focus.**
  - A click goes to the app whose card is under the pointer, and that app becomes focused.
  - A button is acted on only if it belongs to that same card.
  - Keys (`A`, `P`) go to the focused app.
  - The status line shows the focused app.
- **Each app keeps its own store and authority.** In the shell, `MiniAppWorkspace` holds one `MiniAppRuntime` per app. Each has its own `OsCoreStore` and its own `CapabilityAuthority`, so the apps share neither state nor tokens. The demo runs two instances of the demo domain.
- **The compositor gains a workspace path.** `render_workspace` / `present_workspace` take the `AppFrame`s and a fingerprint, and redraw only when the fingerprint, the viewport or the status line changes. The caller folds each app's revision and branches, plus the focus, into the fingerprint. The single-domain `*_from_read_view` path is unchanged.

Rejected alternatives:

- **Giving each app a pixel surface (a texture per app).** The compositor could no longer see the app's buttons. It would lose Dual Projection, per-node Secure Chrome spoof checks and hatching of AI diffs. This stays the exception for microVM windows (ADR-0063).
- **Letting each app draw its own approval gate.** Two apps awaiting approval would show two gates, and an app could imitate one. A single kernel-built gate with a named owner avoids both.
- **One shared store for all apps.** A shared store is simpler to render, but the apps would then share state and capabilities, which removes the isolation that makes several apps safe to run together.

## Consequences

- Several apps run side by side in window and KMS modes, isolated from each other.
- The approval screen stays unique and kernel-built, and it says which app is asking.
- Only one approval is shown at a time. A second app that awaits approval waits until the first is resolved. A queue (ADR-0063's approval dock) is future work.
- The layout is fixed: equal cards in one row. Many apps will need scrolling, workspaces or resizing.
- All apps still run inside `penumbrad` and are compiled into it. Running app logic in sandboxes (B) and separate processes (C) are recorded in TODO.
