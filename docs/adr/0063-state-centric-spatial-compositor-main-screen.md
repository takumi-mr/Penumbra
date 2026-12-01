# ADR-0063: A state-centric spatial compositor as the main screen, with chat reduced to a pointer-bound intent bar

- **Status:** Proposed
- **Date:** 2026-12-02
- **Related:** AGENTS.md invariants 3 and 4, ADR-0001 (capability tokens), ADR-0002 (side-effect levels and approval gate), ADR-0011 (Taffy layout), ADR-0017 (three-layer compositor), ADR-0019 (Scene IR), ADR-0026 (Secure Chrome input routing), ADR-0041 (attested approval), ADR-0060 (microVM sandboxing, proposed), ADR-0061 (delegated approval, proposed), `architecture_docs_part3.md` §9

## Context

The compositor (ADR-0017) already draws confirmed `Main` UI, `ShadowBranch` diff hatching and `Secure Chrome`. No decision yet says what the main screen of the OS is, and the obvious default for an AI shell is a chat window.

A chat-first screen has three problems for this system:

- **It makes the user phrase every action.** Each interaction starts with a prompt, which is a high cognitive load.
- **It hides state.** Running apps, how far each agent has got, and where the risk is would all live in scrollback, in time order, not in a place where they can be seen at once.
- **It turns approval into prose.** Reading "may I run this?" in a transcript is the weakest form of the human-in-the-loop that invariant 4 requires. A structured diff with risk values in `Secure Chrome` is the strongest.

The system already has what a state-centric screen needs: `ViewNodeIr` cards, per-branch diffs, and a compositor that owns the topmost layer.

This ADR proposes the screen model. It does not fix the widget set or visual design.

## Decision (proposed)

### 1. Three regions, with state as the protagonist

The main screen is a **state-centric spatial compositor** with three regions. A chat transcript is not one of them.

1. **Live state canvas (about 75–80% of the screen).**
   - It holds the active `#[ui_component]` cards, microVM windows (virtio-gpu, ADR-0060), and physical I/O meters or waveforms. They are grouped by task into workspaces laid out by Taffy (ADR-0011).
   - Agent work appears **as a change to the card it affects**. A branch's diff is drawn on that card as Layer 1 hatching (ADR-0017) and updates as the branch changes. No "running…" text stream is the primary display.
   - Several agents can have branches open on different cards at once.
   - When a human edits `Main` (for example pinning one hotel card), open branches auto-rebase and their hatching is recomputed. This is the existing auto-rebase behaviour, shown on the card.
2. **Approval and diff dock (right side).**
   - It queues branches awaiting a human and lists the `Irreversible` effects among them: payments, external sends, high-voltage I/O, Git push.
   - It also shows, as a quiet timeline, approvals made by a supervisor agent if ADR-0061 is accepted. The human steps in only on anomalies or limit overruns.
3. **Intent bar (bottom overlay).**
   - It is summoned with a shortcut or kept compact.
   - It is described in section 2.

When no task is selected (cold boot), the screen shows only the intent bar, recent workspace history (Merkle-DAG revisions) and the supervisor's status card, in the style of a launcher. Submitting an intent expands the canvas for that task, and the bar shrinks to the bottom.

### 2. The intent bar is a pointer-bound input, not a chat box

- **It binds context.** Typing while a card or diff highlight is selected sends the instruction with that selection as a **typed reference**, not as text the agent must interpret.
- **The reference carries an attenuated capability.** The compositor, not the application, resolves the selection to the target resource and mints a token narrowed to it (ADR-0001). So the agent receives authority over the selected resource only, and the user does not have to explain the scope in prose.
- **Selection is trusted only if the compositor produced it.** An application or agent cannot name its own scope. This follows the spoofing rejection in ADR-0019.
- **It is an input to the system, not its history.** Past instructions and results belong to the state: branches, diffs, provenance. A conversation log is available as a secondary view, never as the main one.

### 3. Safety boundaries are unchanged by the layout

- **Approving `Irreversible` effects still happens in `Secure Chrome` (Layer 2).** The dock is a queue and an overview in the normal layers. Opening an item for approval raises the structured diff and risk values in Layer 2, with the attestation of ADR-0041. A card, the dock or the intent bar cannot approve an irreversible effect itself. Invariant 4 stays as written.
- **Nothing covers Layer 2.** The intent bar and dock are drawn below it, and the compositor keeps appending it last (ADR-0017, ADR-0026). While `Secure Chrome` is modal, the bar does not accept focus.
- **Dual Projection holds (invariant 3).** Cards come from `ViewNodeIr`. What a human can click and what an agent can call through MCP come from the same `os_ui_macros` expression. The intent bar adds no separate permission path for the agent.
- **Supervisor-approved items are shown honestly.** Whether an item was approved by a human or by an agent, and under which policy, is visible in the timeline. The dock never presents an agent approval as human.

### Rejected alternatives

- **Chat-first main screen.** Rejected for the three reasons in the Context section.
- **A classic icon desktop with a chat sidebar.** It leaves agent activity in the sidebar, away from the state it changes, and gives the compositor's diff layer no clear role.
- **An intent bar that sends free text with no bound context.** The agent would have to infer scope, which pushes authority decisions into prompt interpretation. Binding a typed reference keeps authority in capabilities.

## Consequences

**Positive**

- Current state, agent progress and risk are visible at once, and human edits and agent branches share one space.
- Approval keeps its strongest form: structured diffs in kernel-owned UI, with no new path to commit.
- Scoped instructions get cheaper for the user, and the scope is enforced by a token, not by wording.

**Negative / open questions**

- Selection-to-capability minting is a new security-relevant path in the compositor. It needs its own ADR, tests for refusal cases (selection of a resource the user cannot access, stale selections after a rebase) and care with the capability's lifetime.
- Automatic workspace layout for arbitrary tasks is a design problem. It may need task-type templates, and the Taffy-based layout must stay deterministic enough for snapshot tests (ADR-0029).
- Many parallel branches on one canvas can overload the user. Limits on concurrent visible branches and a way to collapse them are needed.
- The dock's timeline of agent approvals depends on ADR-0061, which is still Proposed. Without it, the dock shows only human-pending items.
- Legacy-app windows (ADR-0017 fallbacks) and microVM windows (ADR-0060) must be placed on the canvas as cards. How that is done is not decided here.
- Implementation depends on the PID 1 compositor milestone for spoofing resistance (ADR-0017). Until then, the layout can be prototyped in the windowed mini-app (ADR-0026).
