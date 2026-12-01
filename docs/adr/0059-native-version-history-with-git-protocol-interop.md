# ADR-0059: Native version history in the core, with Git as an external protocol

- **Status:** Proposed
- **Date:** 2026-12-01
- **Related:** ADR-0003 (single-writer store), ADR-0028 (VFS overlay), ADR-0031 (L7 gateway), ADR-0041 (attested approvals), ADR-0044 (replication log), ADR-0047 (system ABI), ADR-0049 (storage capability), ADR-0051 (bulk state in snapshots), ADR-0058 (AST merge), `TODO.md` `feat/merkle-hlc-sync` and `feat/multi-domain-saga`

## Context

The OS should support Git, so that people and tools can push and pull history to and from GitHub and GitLab.

**Embedding Git as is would be a poor fit.** Git means `.git` directories, a mutable working tree on a POSIX file system, `index.lock`, and `git` commands driven by an agent. That fits the core badly:

- **State would be stored twice.** The core already keeps immutable, structurally shared state (`OsCoreStore`, `imbl`). A Git working tree would be a second, mutable copy of the same files.
- **Branching would hit the disk.** Agents branch through `ShadowBranch` in O(1) memory. Branching through `git checkout -b` or `git stash` means disk I/O and lock contention between parallel agents.
- **Provenance would be lost.** A Git commit records an author, but not which capability authorized the change, which actions produced it, or who approved it.
- **Agents would waste effort on Git itself.** An agent driving Git spends context and steps on branches, staging and conflict resolution, instead of on its task.

**Much of a version-control system already exists.**

- **Content addressing.** The VFS stores files by content: `files` maps a path to a SHA-256 hash, and `blobs` maps the hash to the content (ADR-0028).
- **Branching.** `ShadowBranch` isolates agent edits.
- **Merging.** Auto-rebase three-way merges concurrent edits (line-based, or by syntax tree for Rust, ADR-0058).
- **Approval.** Human approval is the gate to `Main`.
- **Ordering.** Replication orders `Main` changes as an HLC-stamped log (ADR-0044).

What is missing is a **retained history** of `Main`, the ability to send that history out in **Git's wire format**, and **binary** file contents. Today the VFS keeps only UTF-8 text and skips other files when loading.

## Decision (proposed)

We will extend the core's own state management into a version-controlled, content-addressed history. Git becomes **an external protocol the OS speaks**, not something embedded in the core. The work is staged; each stage gets its own implementation ADR.

### 1. The VFS becomes a binary-safe Merkle tree (`feat/vfs-merkle-tree`)

- Blobs become byte strings. Directories become tree nodes keyed by name and hashed from their entries. An unchanged subtree is shared by reference, as in Git.
- The path-level API (`WriteFile`, `DeleteFile`, `base_hash`) and the merge rules (ADR-0028, ADR-0058) stay the same. Merging applies to UTF-8 text; binary files conflict when both sides change them.
- **Internal ids stay SHA-256**, as everywhere else in the codebase. We do not switch to BLAKE3: it would add a dependency, and Git interop needs different ids anyway (see 3).

### 2. `Main` keeps a commit DAG with provenance (`feat/vfs-history`)

- A commit records:
  - its parent commit ids (two for a merge);
  - the root tree hash;
  - the HLC stamp;
  - its origin (human, or which agent);
  - the approver;
  - provenance digests (see "Provenance" below).
- **When commits are made:**
  - **Agent edits stay uncommitted.** They are worked on in a `ShadowBranch`, as today, and do not clutter history.
  - **Approval creates a commit.** Approving a branch (`ApproveBranch`) merges it into `Main` and seals the result as a commit at the same time.
  - **Human edits are committed explicitly.** The human's direct edits accumulate as the pending working state (like Jujutsu's working-copy commit). They become a commit on an explicit commit action, or when a branch is approved over them. Committing every keystroke would be too fine-grained.
- **Provenance:**
  - We record the agent id, the capability token's id, subject and a caveat digest, the approver, and, for irreversible changes, the approval signature (ADR-0041).
  - Token secrets and HMAC signatures are never stored (invariant 1).
  - Prompts are recorded only if the deployment opts in, because they may contain private data.
- **Time travel restores, it does not rewrite.**
  - Going back to an earlier commit creates a new commit that restores that commit's tree, like `git revert` and unlike `git reset`. History stays append-only.
  - External effects already performed (disk flushes, deploys, pushes) are not undone. Undoing them needs compensating effects, which is `feat/multi-domain-saga`.
  - Rewinding several domains at once also needs that saga work. This history starts with the VFS domain; other domains can adopt it later.
- **Replication and storage.**
  - The commit DAG replicates through the existing log (ADR-0044) and snapshot bulk data (ADR-0051).
  - History grows without bound, so compaction (packing old objects, GC of unreachable ones) and Merkle-based incremental sync (`feat/merkle-hlc-sync`) are part of this stage's design.

### 3. Git interop as an export/import adapter (`feat/git-export`, `feat/git-import`)

- **Git object ids differ from our ids.** A Git id is the SHA-1 of a Git-formatted object, for example `"blob <len>\0" + content`. To our knowledge, GitHub does not support SHA-256 object-format repositories. So when exporting, the adapter converts our trees and commits into Git objects, computes their Git ids, and keeps a mapping from our ids to Git ids. Our internal ids are not derived from Git's.
- **Push** builds a packfile and sends it with Git's Smart HTTP protocol (SSH may follow).
  - It is an **`Irreversible` effect**, so it needs human approval like any external side effect.
  - Its network access goes through the transport capability (ADR-0050).
  - Its credentials (token or key) are a host-held capability, like device capabilities. They never reach agent-visible state or a sandbox.
- **Fetch and clone** import Git objects into the VFS history through an effect whose result is applied by the domain. Remote commits keep their own ids and authors, with an imported-from origin.
- **Library choice is left to the implementation ADR.** The choice is between writing the object, pack and protocol code ourselves, or using `gix` (gitoxide, pure Rust). Either way it is a dependency or protocol decision (criteria 1 and 3).

### 4. Later: a working-tree view for legacy tools

- When a Linux-compatible sandbox (MicroVM with virtio-fs) exists, it can be given a projected working tree. The core would record its changes as edits and commits, with no `.git` inside the sandbox. This sandbox does not exist yet.

### Rejected alternatives

- **Embedding `git`/libgit2 and a POSIX working tree in the core.** The file contents would be managed twice, branching would hit the disk and take locks, and provenance would be lost (see Context).
- **Making Git's SHA-1 object format our internal format.** SHA-1 is weak for content addressing. It would tie internal integrity to an external compatibility constraint, and would not cover our provenance fields.
- **BLAKE3 for internal ids.** It is faster, but it would add a dependency and differ from the SHA-256 used elsewhere, without helping Git interop.
- **Rewinding by moving `Main` to an old root (history rewrite).** It loses history, and it cannot account for effects already applied to the outside world.
- **A commit per human action.** It is too fine-grained; the working-state-plus-explicit-commit model is closer to how people use Git.

## Consequences

**Positive**

- Agents never drive Git. They submit actions, and the OS handles branching (`ShadowBranch`), merging (line and AST), committing on approval, provenance and restore. This should lower agents' error rate and token use.
- History records who authorized each change, under which capability, and who approved it. A Git log cannot record that.
- Interop with GitHub and GitLab goes through the existing approval gate, transport capability and credential isolation, instead of a privileged `git` process.

**Negative / open questions**

- Each stage changes persisted and replicated formats: the VFS state layout, the commit objects, and the replication payloads. They need format versioning and migrations.
- The Git adapter is a substantial piece, whether we write it or depend on `gix`.
- Mapping provenance to Git is lossy. Git commits can carry trailers or notes, but GitHub shows only author and committer.
- The commit-granularity model for human edits (explicit commit versus approval) needs to be validated with real use.
- History across all domains depends on `feat/multi-domain-saga`. Until then, history covers the VFS only.
- The legacy-tool view (stage 4) waits on a Linux-compatible sandbox, which is not on the roadmap yet.
