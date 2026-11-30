# ADR-0002: Three side-effect levels and a human approval gate

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** `architecture_docs_part1.md` §2.2, `architecture_docs_part3.md` §9.2, `AGENTS.md` §0.4, ADR-0005, ADR-0009

## Context

Agents need to iterate freely, but some actions (payments, sending email, production deploys, external API writes) cannot be undone. Asking a human to confirm every action causes approval fatigue. Asking for nothing is unsafe.

## Decision

We will classify every operation (MCP tool, RPC, UI action) with a mandatory `SideEffectLevel`. The levels are ordered `ReadOnly < Reversible < Irreversible`.

- `ReadOnly`: checked against the capability token, then executed immediately on the lock-free read path.
- `Reversible`: applied only inside the agent's `ShadowBranch` (ADR-0005). `Main` is never mutated directly by an agent.
- `Irreversible`: execution stops, the branch is frozen (`AwaitingApproval`), and the effect is held as `pending_effect`. It is committed only after a human approves it through the kernel-owned `Secure Chrome` UI (Layer 2), which applications and Wasm guests cannot cover or spoof.

Approval and rejection require a human origin. Human input (`Origin::Human`) is applied to `Main` directly so that input latency stays at zero.

## Consequences

- Humans are interrupted only for irreversible actions, and for high-risk reversible actions under ADR-0009.
- Frozen branches reject further actions (`BranchFrozen`).
- Domain authors must classify each action correctly. Misclassifying an irreversible action as `Reversible` bypasses the gate, so classification needs review.
- `Secure Chrome` integrity depends on the compositor enforcing Z-order and input blocking (ADR-0011).
