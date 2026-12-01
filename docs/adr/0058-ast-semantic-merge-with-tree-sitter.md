# ADR-0058: AST semantic merge for Rust sources with Tree-sitter

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0028 (VFS overlay; it deferred Tree-sitter to this ADR), ADR-0013 (`unsafe` forbidden), ADR-0044 (replication replays transitions), ADR-0046 (PID 1 image)

## Context

The VFS three-way merges an agent's write against concurrent human edits during auto-rebase (ADR-0028). The only merger so far is line-based (`diffy`). It conflicts whenever both sides touch the same lines, even when they edited different functions. The most common case is two edits that both add an item at the same place: the end of a file, or the end of an `impl` block. The design (part 1) calls for merging by syntax tree.

ADR-0028 deferred Tree-sitter for three reasons:

- it is a C runtime with C grammars, so it needs a C toolchain;
- it cannot run under Miri;
- it needs its own ADR.

A second constraint shapes where the merger is chosen. Merging happens inside `check_guard` and `transition`, which are pure, and replicas replay those transitions (ADR-0044). So the merge strategy is part of the domain's semantics. A runtime switch that let the edge and the cloud merge differently would make them diverge.

## Decision

- **Dependencies:** `tree-sitter` 0.27.2 (Rust bindings over the C runtime) and `tree-sitter-rust` 0.24.2 (the Rust grammar, in C). These are the newest releases older than two weeks.
  - Both compile with `cc`: MSVC on Windows, the system compiler on Linux.
  - Our code calls only their safe API, so ADR-0013 is unaffected.
  - They are direct dependencies of `penumbra_vfs`, not behind a feature or runtime setting, so every build of the domain merges the same way. `Cargo.lock` pins the grammar version, which a replica must share with its primary.
- **Selection:** `merger_for(path)` uses `AstMerger` for `*.rs` and `LineMerger` for everything else. More languages can be added to `AstLanguage`.
- **Algorithm (`penumbra_vfs::ast_merge`):**
  - **Units.** A file is split into the top-level named nodes of its syntax tree.
    - A unit's text runs from the end of the previous unit to the end of its node, so it includes the comments, attributes and whitespace in front of it. Concatenating the units, plus the trailing rest, reproduces the file exactly.
    - Units are keyed by kind and name: `fn`, `struct`, `enum`, `union`, `trait`, `type`, `const`, `static`, `mod` and `macro_rules` by name; `impl` by `trait for type`; `use` by its argument.
    - Anything else is keyed by its normalized text, and repeated keys get an occurrence number.
  - **Merge per key:**
    - the same rules as the text merge decide which side wins;
    - an addition on one side is kept;
    - a deletion stands only if the other side left the unit unchanged; otherwise it is a conflict;
    - the same key added on both sides must have identical text.
  - **Containers.** When both sides changed the same `impl`, `trait` or `mod` with a body, its members are merged recursively in the same way. The header and closing part are merged as text. Any other unit changed on both sides is line-merged on its own.
  - **Order.** The order comes from whichever side kept the ancestor's order; if both reordered differently, it is a conflict.
    - A unit added only by the other side is placed after its predecessor on that side.
    - At the same position, the base side's additions come first.
  - **Fallback to the whole-file line merge** in any of these cases:
    - a version fails to parse;
    - the AST merge conflicts;
    - the merged result fails to parse.

    Results are therefore never worse than before. A remaining conflict is reported as `ast:rust`, with the line merger's conflict text.
- **Miri.** Tests that call into Tree-sitter are `#[cfg_attr(miri, ignore)]`. The selection logic, the line merger and the rest of the VFS still run under Miri.
- **Images.** The PID 1 image builds `penumbrad` without default features, which leaves out the VFS and sync; `cargo tree` shows no tree-sitter there. The default `penumbrad` build and the workspace now need a C compiler. CI's Ubuntu runners have one, and README lists it as a prerequisite.

Rejected alternatives:

- **A runtime- or feature-selected merger.** The edge and the cloud could disagree on a merge and diverge.
- **A pure-Rust parser for Rust (`syn`).** It covers only Rust, and it drops comments and formatting unless we rebuild text from spans ourselves. Tree-sitter gives byte ranges for every node, including comments, and has grammars for the other languages we will want.
- **A full structured merge** such as GumTree matching or moves inside function bodies. That is far more code, for diminishing returns; per-item merging with recursion into containers covers the frequent "both added something" case.
- **Running Tree-sitter in a separate process or a Wasm sandbox.** That avoids C in the domain crate, but the merge would no longer be a pure function call inside `transition`.

## Consequences

**Positive**

- Concurrent additions at the same place now merge instead of conflicting. This covers new functions at the end of a file and new methods at the end of the same `impl`. Tests first assert that the line merger conflicts in these cases.
- Edits to different items, attributes and doc comments added to one item while the other side adds another, and reorderings on one side combined with edits on the other all merge. The merged code is checked to parse.
- Real conflicts stay conflicts:
  - the same lines of the same function edited differently;
  - an item modified on one side and deleted on the other;
  - the same name added with different bodies;
  - different reorderings on both sides.
- A VFS-level test rebases an agent's write onto a human's concurrent addition and gets both functions.
- Mutation checks: disabling recursion into `impl` bodies, or the "unchanged on the other side" check for deletions, fails the tests.

**Negative**

- Building the VFS, the sync modes and the default `penumbrad` needs a C compiler (MSVC Build Tools on Windows).
- Each merge of a `.rs` file parses three versions, and the result once more. That is fine for interactive edits up to the VFS's 1 MiB file limit.
- Only Rust is covered. Other languages still merge by line until a grammar is added.
- Changes inside a function body are still merged by line within that function.
- Upgrading `tree-sitter-rust` can change unit boundaries. Primary and replica must be upgraded together; otherwise digest checks catch the divergence and trigger a resync (ADR-0044).
