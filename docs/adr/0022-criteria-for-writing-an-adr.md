# ADR-0022: Criteria for writing an ADR

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** complements ADR-0000, `AGENTS.md` §6, §7

## Context

ADR-0000 and `AGENTS.md` required an ADR for "any decision". Taken literally, that covers naming, test style and minor configuration. The rule cannot be applied consistently, and routine records would bury the important ones. The number of files is not the real problem, since the index keeps them navigable. The problem is an unclear threshold.

## Decision

An ADR is **required** when a decision meets at least one of these criteria:

1. **Costly to reverse:** a data format, protocol, public API or persistence scheme.
2. **Touches an invariant or security boundary:** `AGENTS.md` §0 (capabilities, sandbox, approval flow, Dual Projection, state purity).
3. **Adds, replaces or removes a dependency.**
4. **Deviates from, or goes beyond, the architecture documents** (`architecture_docs_part*.md`).
5. **Changes the development workflow or CI gates:** branch protection, required checks, release process, contributor tooling.
6. **Rejects a credible alternative**, where recording why it was rejected has lasting value.

An ADR is **not required** for:

- Bug fixes, refactoring within existing decisions, and adding tests.
- Bringing docs or README in line with decisions that are already recorded.
- Naming, formatting, and local implementation choices.

**Tie-breaker:** write an ADR if, six months from now, a newcomer would ask "why is it like this?" and the answer would not be evident from the code or the PR.

ADR-0000 remains in force. This ADR only defines when its process applies.

## Consequences

- Contributors and agents share an explicit threshold, so ADRs stay meaningful and are actually read.
- Borderline cases are settled by the tie-breaker. Reviewers may still ask for an ADR.
- When a PR has no ADR, its description should make clear that none of the criteria applied.
