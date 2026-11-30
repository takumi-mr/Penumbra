# ADR-0014: Development workflow, CI gating and release automation

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** commit `e5e95ee`, PR #2, `AGENTS.md` §1–3, §5, `.github/workflows/`

## Context

Humans and AI agents both contribute. `main` must always build, and releases and changelogs should not depend on manual bookkeeping.

## Decision

- `main` is protected. Every change goes through a PR from a prefixed branch (`feat/`, `fix/`, `refactor/`, `docs/`, `chore/`) and is merged with **squash and merge**. Branches must be up to date with `main` before merging.
- Commit messages and PR titles follow Conventional Commits. `release-please` derives SemVer bumps and `CHANGELOG.md` from them.
- CI runs Format Check, Clippy Lint, Test & Build, and Miri UB Check in parallel, and all four are required. For docs-only changes (`*.md`, `docs/**`), a `changes` job skips the Rust jobs but still reports them as successful (PR #2).
- `Taskfile.yml` is the local entry point (`task check`, `task verify`). `.gitattributes` enforces LF line endings.

## Consequences

- `main` history is linear and readable, and releases are automated.
- Requiring up-to-date branches forces rebasing or merging when `main` moves. Fast-moving `main` can mean several CI rounds per PR.
- Documentation PRs merge quickly without running the Rust toolchain.
