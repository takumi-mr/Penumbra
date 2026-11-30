# ADR-0010: Loopback-only interactive approval console

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** PR #5, `approval_console.rs`, `main.rs`, ADR-0002, ADR-0012

## Context

Milestone 1 requires a working approve/reject loop before the GPU `Secure Chrome` exists. In `--mcp-stdio` mode, stdout carries JSON-RPC, so approvals cannot share that channel. The human approval path must also stay out of agents' reach.

## Decision

- `ApprovalConsole` is an interactive CLI for live review. Its commands are `list`, `inspect`, `approve`, `reject` and `cancel`, and branch IDs can be given by prefix. It shows diffs and risk factors.
- In MCP mode, `ApprovalConsoleServer` runs alongside the router on a **loopback-only** TCP address and rejects non-loopback binds. It requires an ephemeral token, which is compared in constant time. Logs and the connect command go to stderr so that the JSON-RPC stream on stdout stays clean.
- A human connects from another terminal with `--approve-console <addr> --token <token>`. A standalone `--interactive` mode and `task interactive` are also provided.

## Consequences

- The full human-in-the-loop cycle can be exercised from a terminal today.
- The console is a temporary stand-in for the kernel-protected Layer 2 UI. A local process that holds the token could approve, which is weaker than `Secure Chrome` combined with hardware attestation (Milestones 2–4).
- The token is printed to stderr. Anyone who can read the operator's terminal can approve.
