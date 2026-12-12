# ADR-0106: Launch and close apps with kernel-built controls, from a fixed catalog

- **Status:** Accepted
- **Date:** 2026-12-10
- **Related:** AGENTS.md invariants 1 and 4, [ADR-0019](0019-scene-ir-builder-with-spoof-rejection.md), [ADR-0070](0070-bootstrap-root-provisioner-and-unprivileged-launcher.md), [ADR-0095](0095-multiple-apps-composed-as-cards-on-one-screen.md)

## Context

The workspace (ADR-0095) started a fixed set of apps at boot. A person could not start or stop one, and an app whose store task died stayed on screen as if it were alive. Its last snapshot could even keep Secure Chrome open for an approval that nothing could accept.

ADR-0070 (Proposed) describes the target: an unprivileged, sandboxed launcher that only requests a spawn, which is approved and carried out by separate processes. None of those processes exist yet, and all apps are compiled into `penumbrad`.

## Decision

- **The shell starts apps from a fixed catalog** (`APP_CATALOG`). It assigns the id and title. One instance per id runs at a time. Each instance gets a new store and a new `CapabilityAuthority`.
- **The controls are kernel nodes.** The composer builds a launcher bar, a close button on each card and a restart button on a stopped card. Their ids start with `kernel:` and their kinds are reserved, so the composer drops any app node that imitates them.
- **Only a human click reaches them.** There is no MCP tool, store action or other path for an agent to launch or close an app. Secure Chrome blocks these controls like everything else below it.
- **Closing discards the app.** Its store is shut down and running effects are cancelled. Its state and unapproved `ShadowBranch`es are lost. There is no confirmation.
- **A store task that ends without a request marks the app as stopped.** Its view is not drawn, it gets no input and it cannot own the approval gate. Restart replaces it with a fresh instance.

Rejected alternatives:

- **The ADR-0070 launcher now.** Without the sandbox and the separate processes it would add an app and a domain action but no isolation.
- **Restarting a stopped app automatically.** Its state would vanish without the person noticing, and a deterministic fault would loop.
- **Keeping the last view of a stopped app on screen.** It would look usable while every button fails.

## Consequences

- Apps can be started, closed and restarted in window and KMS modes, by pointer only.
- This claims no new security boundary: the shell holds the power to spawn, in the same process as everything else. ADR-0070 remains the target.
- Only a dead store task is detected. A panic in `project_view` runs on the UI thread and still takes down the shell, and a failed effect task does not mark the app.
- State does not survive a close or restart, because the demo stores are in memory.
