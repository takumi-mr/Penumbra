# ADR-0000: Record architecture decisions

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** `AGENTS.md` §7, `docs/architecture_docs_part1.md`–`part4.md`

## Context

The architecture documents (`architecture_docs_part1–4.md`) describe the target design, but they do not record *why* decisions were made, which alternatives were rejected, or how decisions changed during implementation. Several decisions so far exist only in PR descriptions and commit messages: the risk escalation policy (#3), the approval console (#5), the Taffy layout engine (#6), and the `im` → `imbl` replacement (#7). Both human developers and AI agents work on this repository, so the rationale needs to be discoverable in the repository itself.

## Decision

We will record every architecturally significant decision as an Architecture Decision Record (ADR) in `docs/adr/`.

- One decision per file, named `NNNN-kebab-case-title.md` with a zero-padded sequential number.
- ADRs are written in **English**, using the sections in [`template.md`](template.md): Status, Context, Decision, Consequences. Keep them concise.
- Status is one of `Proposed`, `Accepted`, `Deprecated`, or `Superseded by ADR-XXXX`. An accepted ADR is not rewritten. To change a decision, write a new ADR and mark the old one as superseded.
- An ADR is added in the same PR as the change it justifies, and listed in [`README.md`](README.md).
- The architecture documents remain the description of the target design. ADRs record the decisions and deviations.

## Consequences

- The rationale behind decisions survives beyond PR threads and is available to agents working in the repository.
- Decisions that are already in place get backfilled ADRs (0001–0017) reconstructed from the design documents, commit history and PRs #1–#7.
- Each decision-bearing PR needs a little extra writing. The rule is enforced through `AGENTS.md` and review, not tooling.
