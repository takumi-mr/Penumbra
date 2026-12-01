# ADR-0052: Detect dead sync links with QUIC keep-alive and reconnect them automatically

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0044 (edge-primary replication log), ADR-0045 (QUIC state sync), ADR-0051 (bulk state in snapshots)

## Context

ADR-0045 leaves reconnection to the caller: `EdgeSync::closed` reports a dropped link, and nothing reconnects it. There was also no QUIC transport configuration. quinn's defaults close a connection after 30 s without traffic and send no keep-alives. As a result:

- an idle but healthy session was dropped after 30 s;
- the cloud accepted exactly one connection, so it could not take back an edge that restarted or changed networks.

`penumbrad` needs to run a sync link for hours or days (`feat/penumbrad-sync`).

## Decision

- **Keep-alive.** `SyncConfig` gains two fields, applied to both the client and server `TransportConfig`:
  - `keep_alive`, a PING interval (default 5 s);
  - `idle_timeout`, the timeout after which the link counts as dead (default 20 s, about three missed keep-alives).

  An idle session stays up, and a dead peer or a cut network is detected within `idle_timeout`.
- **Edge supervisor.** `EdgeSync::supervise(network, bind, cloud, config, store, policy)` returns an `EdgeSupervisor`. It runs a task that:
  - connects;
  - waits for the session to close;
  - waits with exponential backoff (`ReconnectPolicy`, default 0.5 s doubling to 30 s, reset after each successful connection), then reconnects.

  Failed attempts are retried the same way: the cloud not up yet, a handshake timeout, or a pinning mismatch. Every new session starts with a full snapshot (ADR-0044), so changes made while disconnected reach the replica without a separate catch-up protocol.
- **Cloud supervisor.** `CloudListener::serve(replica)` returns a `CloudSupervisor`. It keeps accepting connections:
  - A new connection replaces the current session and closes the old one. Only one edge is the primary for a replica (ADR-0044), so the newest connection is the reconnecting edge.
  - Rejected connections are logged, and the supervisor keeps accepting. Examples are an unpinned certificate and a domain or protocol mismatch.
  - `session()` and `subscribe_session()` expose the current `CloudSession` for cloud AI requests.
- **Observability.** Both supervisors publish `LinkStatus { state, sessions }` through a `watch` channel. The states are `Connecting`, `Connected { remote }`, `Disconnected { reason, retry_in }` and `Stopped`. `shutdown()` closes the session and stops the task.
- `CloudSession` gains `closed()` and `disconnect(reason)`, so a shared (`Arc`) session can be watched and closed.

Rejected alternatives:

- **Resuming from the last applied revision instead of a full snapshot.** This would need the edge to keep a log backlog and a negotiation step. Snapshots already exist, are verified, and are bounded in size. Incremental catch-up belongs with Merkle verification in `feat/merkle-hlc-sync`.
- **Jittered backoff.** There is one edge per replica (1:1), so many clients reconnecting at once is not a concern. Jitter would also need injected entropy (ADR-0048) for little gain.
- **The cloud refusing a second connection while one is open.** A restarted edge would then be locked out until the old session timed out.
- **An application-level heartbeat on the replication stream.** QUIC's PING frames already do this, without extra frames or a protocol change.

## Consequences

**Positive**

- Sync links survive idle periods, restarts on either side and network cuts.
- Loopback tests cover:
  - reconnection and resync after the cloud drops the session, including a change made while disconnected;
  - an edge started before the cloud is listening, which keeps retrying until the cloud comes up;
  - a cloud that rejects an unpinned edge and keeps serving the pinned one;
  - the backoff sequence.
- Mutation checks: an edge that stops after one session, or a cloud that stops after a disconnect, fails the reconnection test.

**Negative**

- Every reconnection sends a full snapshot, including VFS blobs. The cost of a flapping link grows with the workspace size.
- A dead link is only noticed after `idle_timeout`. Until then the cloud shows the old session as connected, and agent requests sent in that window fail with `Closed`.
- Keep-alives cost a small packet every 5 s per link.
