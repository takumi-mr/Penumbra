# ADR-0053: penumbrad sync modes with a persistent node identity

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0040 (host syscall lockdown), ADR-0045 (QUIC state sync), ADR-0047 (platform boundary), ADR-0049 (storage capability), ADR-0050 (transport), ADR-0051 (VFS replication), ADR-0052 (reconnection)

## Context

`penumbra_sync` can now replicate the VFS (ADR-0051) and keep a link alive (ADR-0052), but `penumbrad` does not expose it. Running it as a process raises three questions:

- **Identity.** Each side pins the other's certificate fingerprint. If identities are generated at startup, neither side can be configured before both are running: the cloud needs the edge's fingerprint to accept it, and the edge needs the cloud's to connect. Identities therefore have to persist. They contain a private key, so they must not be readable by other users. Non-platform crates may not touch the filesystem directly (ADR-0049).
- **Lockdown.** The headless modes deny all filesystem access after startup (ADR-0040), but the edge has to read and write the workspace it replicates.
- **Image size.** quinn and rustls must stay out of the PID 1 image (ADR-0050).

## Decision

- **CLI.**
  - `--sync-identity <file>` is required for every sync mode. The file is created if missing.
  - `--sync-fingerprint` prints this node's fingerprint and exits, so operators can exchange fingerprints before first start.
  - `--sync-listen <ip:port>` (cloud) runs a VFS replica and keeps accepting the edge.
  - `--sync-connect <ip:port>` (edge) runs the VFS primary and keeps it replicated. Options:
    - `--sync-bind` sets the local address (default: the wildcard of the peer's address family);
    - `--vfs-root <dir>` grants storage for that directory only and mounts it at startup.

    It also opens the loopback approval console (ADR-0036), so a human can review and approve branches from cloud agents.
  - `--sync-peer <fingerprint>` is required for both modes. It takes 64 hex digits, with or without `:` separators (`Fingerprint: FromStr`).
  - Addresses must be IP addresses. Name resolution is not part of the transport (ADR-0050).
- **Persistent identity.**
  - `NodeIdentity::to_bytes` / `from_bytes` use the format `PNID 0x01 | cert length (u32 BE) | cert DER | PKCS#8 key DER`. `from_bytes` checks that the key matches the certificate by building a TLS config.
  - The file is handled by the platform function `penumbra_hal::secret::load_or_create(path, generate)`:
    - it creates the file with `create_new`, and on Unix with mode 0600;
    - on Unix it refuses a file that group or others can access, like ssh does with private keys;
    - it caps the size at 64 KiB;
    - if generation fails, it writes nothing.
- **Order and lockdown.**
  1. The identity is loaded or created, and the `--vfs-root` storage is opened, before the lockdown is applied.
  2. The lockdown policy then adds `--vfs-root` to the read-write paths. Everything else stays denied.
  3. QUIC uses `AF_INET` / `AF_INET6` UDP sockets, which seccomp already allows.
- **Domain.** The sync modes replicate the VFS: the workspace the cloud AI acts on. The demo `WorkspaceDomain` stays in the boot demo and MCP modes.
- **Feature.** `penumbrad` gets a `sync` feature (on by default) that brings in `penumbra_sync`, `penumbra_vfs` and `penumbra_hal_net/quic`.
  - The PID 1 image builds with `--no-default-features`, so it still has no quinn.
  - Without the feature, any `--sync-*` flag is rejected with an explanation.
- **Output.** Both modes print one line for each change in link state (`sync link … sessions=N`) and in VFS state (`vfs revision=R files=F`). They run until the process is stopped.

Rejected alternatives:

- **Ephemeral identities with trust on first use.** The first connection would be unauthenticated, which defeats pinning (ADR-0045).
- **Keeping identities in `TreeStorage` (ADR-0049).** That storage is for UTF-8 workspace trees and cannot set file permissions; a private key needs owner-only access.
- **Opening the identity after the lockdown with a Landlock grant for its file.** That needs one more writable path for the whole life of the process, only to read a few bytes at startup.
- **Replicating `WorkspaceDomain` or choosing the domain with a flag.** The VFS is the real workload. A domain flag would double the CLI surface without a current use.
- **Exposing the cloud session to a cloud AI over MCP in this change.** It is a separate feature with its own capability questions. `CloudSupervisor::session()` is ready for it.

## Consequences

**Positive**

- Two `penumbrad` processes can replicate a workspace over pinned mutual TLS, reconnect on their own, and keep the same identities across restarts.
- An end-to-end test runs both processes under the default lockdown. It checks:
  - fingerprint creation and reloading;
  - workspace files reaching the replica;
  - the restarted edge reconnecting with the same identity;
  - the CLI errors for a missing identity, a missing peer, a bad fingerprint, a host name and conflicting modes.
- Mutation check: without the Landlock grant for `--vfs-root`, the edge cannot load the workspace on Linux and the end-to-end test fails.
- Tests also cover the secret file (0600 permissions, refusing a group-readable file, size limits, no write on a failed generation) and the identity encoding (round trip, truncation, a key that does not match the certificate).

**Negative**

- The default `penumbrad` build now includes quinn, rustls and ring. The PID 1 image does not.
- On Windows the identity file relies on the user profile's default ACL; there is no explicit owner-only check.
- The edge mounts once at startup. Later changes to files on disk are not picked up until a human or an agent remounts. A file watcher is follow-up work.
- The cloud only replicates. Serving cloud AI requests through the session needs its own interface and is follow-up work.
