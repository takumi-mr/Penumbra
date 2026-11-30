# ADR-0021: `CLAUDE.md` as a symlink to `AGENTS.md`

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** `AGENTS.md`, `CLAUDE.md`, ADR-0000

## Context

`AGENTS.md` holds the rules for both humans and AI agents. Claude Code reads its project instructions from `CLAUDE.md`, not from `AGENTS.md`. Keeping two copies would let the instructions drift apart, which is the same single-source problem that Dual Projection (ADR-0006) solves for UI and MCP.

## Decision

We will add `CLAUDE.md` as a **symbolic link** to `AGENTS.md`, stored in git with mode `120000`. `AGENTS.md` remains the only file to edit, and `CLAUDE.md` is never edited directly.

Alternatives rejected:
- A copied file: drifts over time.
- A `CLAUDE.md` that only says "see AGENTS.md": relies on the agent following the pointer instead of loading the rules directly.

## Consequences

- Every agent tool sees identical instructions, with no synchronization work.
- On Windows, `CLAUDE.md` is checked out as a real link only when `core.symlinks=true` and symlinks can be created (Developer Mode or admin rights). Otherwise git writes a plain text file containing `AGENTS.md`, and Claude Code would not see the rules. Windows contributors must enable symlink support.
- Edits must target `AGENTS.md`. Some editors replace a symlink with a regular file when saving through it, and such a change would show up in review as a mode change of `CLAUDE.md`.
