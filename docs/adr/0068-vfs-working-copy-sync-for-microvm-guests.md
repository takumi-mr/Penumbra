# ADR-0068: Connect microVM guests to the VFS by syncing a working copy through the guest ABI

- **Status:** Accepted
- **Date:** 2026-12-02
- **Related:** ADR-0028 (VFS overlay), ADR-0060 (hybrid sandboxing, proposed), ADR-0066 (guest ABI), ADR-0067 (microVM tier), AGENTS.md invariants 1 and 4, `TODO.md` `feat/microvm-vfs`

## Context

ADR-0060 says a guest's file system is a view of the VFS overlay (`virtio-fs` or `virtio-blk`), and that its changes become VFS edits in a `ShadowBranch`. The first VMM, Firecracker, has no `virtio-fs`. With `virtio-blk` the host would have to build a file system image from the VFS (for example ext4, which has no pure-Rust writer here) and parse the guest's changes back out of a raw disk. A tool inside the guest also needs ordinary files, not a protocol.

The VFS already is a `StateDomain` whose tools (`vfs.list_files`, `vfs.read_file`, `vfs.write_file`, `vfs.delete_file`) the guest ABI of ADR-0066 carries unchanged. Reads see the guest's own branch draft.

## Decision

- **A working copy, synced through the guest ABI.** A guest **pulls** the VFS into a local directory (`list_files`, then `read_file` for each), runs its tools on ordinary files, and **pushes** the difference back.
  - A push sends only what changed: new files (`write_file`), changed files (`write_file` with the `base_hash` the file started from) and deleted files (`delete_file` with `base_hash`). Unchanged files send nothing, so a clean working copy never creates a branch.
  - Each file is its own host call, so each goes through the capability check and into the guest's `ShadowBranch`. `Main` changes only on approval (invariant 4). A change to a file the human also edited is three-way merged by the VFS; a conflict is refused for that file only and reported, and the rest of the push goes through.
  - The guest holds no capability for any of this: a token narrowed to read-only can pull but every push is refused by the host.
- **The sync logic is a pure module of `penumbra_guest_abi`** (`workspace`: `pull`, `push`, and a `LocalTree` trait for the guest's storage). It uses no file system itself. A guest also refuses unsafe paths from the host (absolute, `..`, empty or backslash components) before writing anything.
- **`penumbra_guest_abi` gets a `host` feature**, on by default: the gateway and proxy need the store, the SDK, wire format, framing and sync do not. A guest binary builds with `default-features = false` and links only `capnp`, `serde_json`, `thiserror` and `penumbra_ipc`.
- **`penumbra_guest_agent` is a guest-side init** (a static Linux binary): it connects over vsock, pulls, runs a named tool on the working copy, pushes, prints a report and restarts the VM. If the host refuses a file it exits, so the guest panics and the host reports a failure rather than a clean halt (ADR-0067). The two tools it ships (`noop`, `uppercase`) exist to test the path end to end; real tools are ordinary programs run between a pull and a push.
- **A VM may boot from an initramfs alone.** `VmConfig` gains `initrd`, and `root_disk` becomes optional (a VM needs at least one). The manifest gains `initrd`. This keeps the guest minimal and needs no disk image.
- **New dependency: `vsock`** (a small safe wrapper over `AF_VSOCK`), used only by the guest agent. `rustix` has no vsock address type, and building one needs `unsafe`.
- **`penumbra_guest_agent` is a platform crate for the guest** (ADR-0047): it uses the guest's file system and OS bindings directly. It is listed with the others in `check-core-purity.sh` and AGENTS.md, and a rule keeps the store, core and capability crates out of its dependencies.

Rejected alternatives:

- **A writable `virtio-blk` image.** The host needs a file system writer and a parser of untrusted guest-written file systems, and the change set is only known after the VM stops.
- **`virtio-fs`.** Firecracker does not support it, and it would need a host-side file server.
- **A guest-side Python script with hand-built messages.** It cannot run real tools on files and does not test the SDK.

## Consequences

- A tool in a microVM edits the VFS with the same guarantees as any agent: isolation, merge or conflict on rebase, capability checks per call, and approval before `Main` changes.
- Files are UTF-8 text of at most 1 MiB each and 4096 per mount (limits of the VFS, ADR-0028). Binary files and large trees are not synced.
- A push is not atomic across files: some files can be accepted and others refused. The branch holds what was accepted, and the human sees it before approving.
- A pull copies everything under the prefix. Large workspaces will need a prefix or an incremental sync.
- Running the guest agent for real needs the same setup as ADR-0067 plus a static build: `cargo build -p penumbra_guest_agent --target x86_64-unknown-linux-musl --release`. The real-VM tests run only when `PENUMBRA_FIRECRACKER_DIR` and `PENUMBRA_GUEST_AGENT` are set, and otherwise pass as skipped.
- `penumbrad` still does not create the microVM tier (ADR-0067). Network access and general-purpose tools (a compiler, a shell) in the guest are not provided: the guest image is a single binary.
