# ADR-0082: Git export and import with a self-written protocol layer behind a host-held remote capability

- **Status:** Accepted
- **Date:** 2026-12-03
- **Related:** ADR-0059 (native history with Git interop, proposed), ADR-0081 (commit DAG), ADR-0079 (Merkle tree), ADR-0073 (credential injection, proposed), ADR-0041 (attested approval), ADR-0049 / ADR-0050 (storage and transport capabilities), ADR-0047 (platform boundary), `TODO.md` `feat/git-export`, `feat/git-import`

## Context

ADR-0059 §3 stages Git as an external protocol the OS speaks: convert our commits to Git objects, push them with Smart HTTP as an approved `Irreversible` effect, and import a remote's history. It left two choices to this ADR: write the object, pack and protocol code ourselves, or depend on `gix`. It also left open where the mapping between our ids and Git ids lives, how a credential reaches a request, and what to do with what Git has and the VFS does not.

Constraints from the repository:

- `unsafe_code` is forbidden and the pure crates run under Miri. Every new dependency widens that surface.
- A credential must never appear in a `State`, `Action`, `Effect`, `EffectResult`, log or diff (ADR-0073 §1). Those are all serialized, replicated and shown to the approver.
- The VFS keeps text and binary files by SHA-256, has no file modes, no symbolic links and no empty directories, and limits paths and file sizes (ADR-0079).
- The store seals a commit on every approval (ADR-0081), whether or not the tree changed.

## Decision

### 1. A self-written, pure `penumbra_git` crate, not `gix`

We will write the Git formats and the client side of Smart HTTP ourselves. The crate has two dependencies, `sha1` and `flate2` (with the pure-Rust `miniz_oxide` backend), and no async runtime, socket, TLS or file-system access. It contains:

- `object`: blob, tree and commit encoding and parsing, SHA-1 ids, Git's tree ordering (a directory sorts as if its name ended in `/`), and `check_ref_format` rules for branch names.
- `pack`: a writer that stores every object whole, and a reader that resolves `OFS_DELTA` and `REF_DELTA`. The reader bounds object count, object size and total inflated size, verifies the checksum, and checks each declared size.
- `pktline` and `protocol`: pkt-line framing, ref advertisement, `report-status`, and the `want`/`have`/`done` request with side-band-64k responses (protocol v0/v1, SHA-1 object format).
- `client`: `push` and `fetch` over the `GitRemote` trait. A push states the ref value it expects and is rejected if the remote moved (the guarantee of `--force-with-lease`). A fetch must fast-forward the history we already have and is rejected if the remote diverged.
- `memory`: an in-memory server that speaks the same bodies, used by tests of both sides.

Rejected: **`gix`.** It is a very large dependency tree to audit and to keep under `unsafe_code = "forbid"` and Miri, and it would still need our own HTTP transport (the transport capability of ADR-0050) and our own credential handling. The formats we need are small and fully specified. The risk of writing them is correctness, which we contain by testing against the real `git` binary (see Consequences). Rejected: **shelling out to `git`.** It brings back a `.git` directory, a POSIX working tree and a privileged process (ADR-0059 Context).

### 2. The remote is a capability that holds the URL and the credential

`GitRemote` (`advertise` and `rpc`, both keyed by an **alias**) is granted to the VFS through `VfsContext::with_git_remote`, as storage is (ADR-0049). An agent names only an alias and a branch (`vfs.git_push`, `vfs.git_fetch`). The guard rejects an alias that is not made of letters, digits, `.`, `_` and `-`, so a URL cannot be smuggled in, and rejects branch names that `git check-ref-format` would refuse.

The host implementation is `penumbra_net::SmartHttpRemote`. It maps an alias to an address, a path, optional TLS settings and an optional credential (`Bearer` or `Basic`). The credential has no `Serialize` implementation and a redacted `Debug`, is applied only to the outgoing request, and never appears in an error (errors carry a status code, never a header or a body). Redirects are not followed, a response must carry the expected Git content type (an HTML sign-in page is rejected unread), responses are size-capped, and each request has a timeout. TLS trust roots come from the host.

This is the first part of ADR-0073 §4A (the host-side effect path). It does not implement `CredentialStore`, the egress profile or response scrubbing; the credential is an in-memory value the host sets when it builds the rule.

### 3. Export: map ids, carry provenance as trailers

- **Mapping.** Our ids stay SHA-256. Git ids of blobs and trees follow from content, so only commits need a table. `VfsState.git` (`GitLinks`) holds `our commit id -> Git commit id` and, per `"<alias> <ref>"`, the Git tip that remote last had. It is serialized, replicated and covered by a Merkle leaf.
- **Plan.** `VfsState::plan_git_push` is a pure function. It converts the first-parent history, finds the remote's last known tip in it, and sends only the commits after that tip with the trees and blobs not already in the tip's tree. It refuses when there is no history, nothing new, or the remote's tip is not in our history (fetch first).
- **Effect.** `VfsAction::GitPush` is `Irreversible`, so it needs the attested human approval (ADR-0041) like any external effect. The transition builds `VfsEffect::GitPush` carrying the plan; the executor calls `client::push`; the result records the mapping and the new remote tip. `ActionMeta::external_destination` is `git:<alias>` so the risk policy sees the destination.
- **Commit content.** The author is the origin (`human:alice`, `agent:builder`), and the committer is the approver when there is one. The message is ours followed by trailers: `Penumbra-Commit`, `Penumbra-Origin`, `Penumbra-Approver`, `Penumbra-Token-Id`, `Penumbra-Scope-Digest`, `Penumbra-Approval-Digest`. These are digests and ids, not secrets; the token subject and anything secret are not written. Mapping provenance to Git is lossy by nature (ADR-0059).

### 4. Import: keep the remote's identity, skip what the VFS cannot hold

- **Effect.** `VfsAction::GitFetch` is `Irreversible` because it moves Main. Its guard requires a clean working tree and a fast-forward: the history head must be the commit the remote ref last pointed to, or the history must be empty (a clone). `VfsEffect::GitFetch` runs `client::fetch`, which checks that the pack reaches back to the base commit. `VfsState::apply_git_fetch` then converts the objects (a pure function) and moves Main to the remote tip. If the history head changed between planning and applying, nothing is imported.
- **Identity.** An imported commit has `CommitOrigin::Imported { source, git_id, author, committer }` with the author and committer lines exactly as Git wrote them, the message verbatim, and an HLC derived from the committer time. Its Git id is recorded in the mapping, so exporting it again to another remote rebuilds the commit and requires the same id. If it cannot be rebuilt byte for byte (a signed commit, or entries we dropped), that export is refused instead of publishing a different history.
- **What is skipped, and reported.** Symbolic links, submodules, files over `MAX_FILE_BYTES`, non-UTF-8 names, any path `normalize_path` rejects (including a `.git` component, in any case), and empty directories. An executable bit is dropped: every exported file is `100644`.
- **Size.** Fetched objects travel in the effect result, which is logged and replicated, so a fetch is capped at 64 MiB.

### 5. A seal with nothing to seal is a no-op

`VfsState::seal_commit` now returns the state unchanged when the tree equals the history head's. The store seals on every approval, so approving a state-neutral action (a push, or a fetch) would otherwise add an empty commit, move the head, and make the pending fetch fail its head check. This changes ADR-0081's "approval seals a commit" to "approval seals a commit when it changed the tree", which matches ADR-0059 ("approval creates a commit" of the merged result).

## Consequences

**Positive**

- A release can be pushed from the OS only after a human approves a structured action on a named alias, and an agent never sees the URL or the token.
- A remote's history can be cloned and fast-forwarded into the VFS with its own commit ids and authors kept.
- The Git layer is pure Rust with two small dependencies, is covered by Miri-compatible tests, and is checked against the real `git`: a pack we write passes `git unpack-objects --strict`, `git index-pack --strict` and `git fsck --strict`, and a delta-compressed pack that `git pack-objects` writes reads back to exactly the objects `git rev-list --objects` lists (`tests/real_git.rs`, skipped when `git` is absent).

**Negative / follow-up**

- We now own a Git implementation. Only the client side of protocol v0/v1 with SHA-1 is covered. Missing: protocol v2, SSH, SHA-256 repositories, shallow and partial clones, tags and multiple refs, force pushes, deleting refs, and delta search when writing (packs are larger than `git`'s).
- History is first-parent and linear. Importing a merge commit keeps its parents, but exporting follows the first parent only.
- The VFS is lossy against Git: modes, symlinks and submodules are dropped on import. After an import that skipped entries, an incremental fetch that reuses an unchanged subtree the server did not resend fails with a clear error; a fresh clone fixes it. A table from Git tree ids to ours would remove this.
- Fetch has no merge: a diverged history is rejected, not integrated. Integrating it is the history-level merge that ADR-0059 does not yet design.
- The credential is held in process memory by the rule. `CredentialStore`, the egress profile, response scrubbing and the private-address check of ADR-0073 remain open, and `penumbrad` does not yet build a `SmartHttpRemote` from configuration, so the daemon cannot push until that wiring exists.
- Provenance in Git is only trailers. A host shows author and committer; the approval signature digest is not verifiable from the Git side.
