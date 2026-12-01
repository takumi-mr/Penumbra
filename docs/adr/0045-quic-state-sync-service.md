# ADR-0045: StateSyncService over QUIC streams with Protobuf framing and pinned mutual TLS

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0016 (edge–cloud sync, Proposed), ADR-0031 (rejected `tonic` + `prost-build`), ADR-0041 (attested approvals), ADR-0044 (edge-primary replication), `architecture_docs_part3.md` §10.2, `TODO.md` `feat/quic-action-sync`

## Context

ADR-0044 gave the store a replication log and read-only replicas. The design (§10.2) joins edge and cloud nodes with a `StateSyncService` that streams bidirectionally over QUIC. It uses three independent streams:

- Stream 0: human operations and approvals
- Stream 1: `ShadowBranch` diffs
- Stream 2: bulk data.

Keeping them separate means a large transfer never blocks the others (no head-of-line blocking), and QUIC connection migration survives network switches.

`TODO.md` named `quinn` + `tonic`, but `tonic` is gRPC over HTTP/2 on TCP. gRPC over QUIC needs HTTP/3, and `tonic` has no stable HTTP/3 transport. ADR-0031 also rejected `tonic` + `prost-build` because it requires `protoc`.

## Decision

**Transport.** One `quinn` connection from the edge to the cloud. The edge opens three bidirectional streams, and each starts with a tag byte that identifies its role:

| Stream | Direction | Carries |
| :-- | :-- | :-- |
| 0 | edge → cloud | `Hello` (protocol version, domain name, HLC node id), then the ADR-0044 replication log |
| 1 | both | cloud agent `AgentRequest`s; the edge's `AgentResponse`s and `BranchUpdate`s (shadow updated, approval required, conflicted, approved, rejected) |
| 2 | both | snapshots in 256 KiB chunks with a SHA-256 over the whole; `ResyncRequest`s from the cloud |

**Messages.**

- Protobuf, defined in `proto/state_sync.proto` and written as `prost` derives, so no `protoc` is needed.
- Each message is framed like gRPC: a 1-byte compression flag, which must be 0, and a 4-byte big-endian length. Compressed or oversized frames are rejected before the payload is read. The default limit is 16 MiB per message, and an assembled snapshot is capped at 256 MiB.
- Domain values (actions, effect results, states, diffs, outcomes, tokens) are serde JSON inside `bytes` fields, because they differ per domain.

**Authority (edge-primary, ADR-0044).**

- The cloud's store is a `Replica`. The edge sends a snapshot first, after subscribing to the log, and then the log. The cloud queues log entries until the snapshot is applied. It requests a resync on a gap or digest mismatch. The edge also resends a snapshot when its log subscription lags.
- Cloud agents can only send `AgentRequest`s. The edge dispatches them as `Origin::Agent`, with the token verified by the edge's own `CapabilityAuthority`. So a cloud agent can do no more than its attenuated token allows, and everything it does lands in a `ShadowBranch` on the edge.
- Approvals cannot be sent over the link. Irreversible effects still need the edge's signed approval (ADR-0041) and run only on the edge.

**Authentication.**

- Each node has a self-signed P-256 certificate (`NodeIdentity`, `rcgen`) and is configured with the peer's SHA-256 certificate fingerprint.
- Custom `rustls` verifiers on both sides accept only the pinned certificate. They still verify the TLS 1.3 handshake signatures with the `ring` provider.
- Client certificates are mandatory, only TLS 1.3 is allowed, and the ALPN is `penumbra-sync/1`.
- Both directions refuse unpinned certificates. Because of TLS 1.3 ordering, a rejected client may see its connection complete and then be closed by the server.

**API.** The new crate `penumbra_sync` (`crates/net/`) depends on store, core and capability, plus `quinn`, `rustls`, `rcgen` and `prost`.

- `EdgeSync::connect`, `rebind` (connection migration), `closed` and `close`
- `CloudListener::bind` and `accept`
- `CloudSession::dispatch_agent`, `subscribe_branch_updates`, `request_resync`, `wait_until_synced`, `edge_address` and `close`

`check-core-purity.sh` keeps it away from the UI, sandbox, MCP, HTTP gateway, HAL and lockdown crates, and no other crate may depend on it.

**Dependencies.** `quinn` 0.11 (`runtime-tokio`, `rustls-ring`; no platform verifier) and `prost` 0.14 (derive only). `rand_pcg` is pinned to 0.10.2 because 0.10.3 is under two weeks old.

Rejected alternatives:

- **`tonic` over HTTP/2 (TCP).** It is interoperable gRPC, but all streams share one TCP connection, which causes head-of-line blocking, and there is no connection migration. It also needs `protoc`.
- **Experimental HTTP/3 adapters for `tonic`.** Immature, and they still need `protoc`.
- **A private CA.** It adds certificate issuance and revocation for what is a pairing between an edge and its cloud. It can be added later if node fleets need it.
- **Typed Protobuf messages for domain values.** Each domain would need its own schema; JSON keeps the transport domain-generic.

## Consequences

**Positive**

- Loopback tests run two nodes end to end and cover:
  - snapshot, then the live log
  - cloud agent actions isolated in edge branches, branch updates, and edge approval replicating back
  - forged and out-of-scope tokens refused
  - an irreversible publish that needs the edge's signature, with its effect running once and its result replicated
  - unpinned certificates refused in both directions
  - a mismatched domain refused
  - resync on request
  - connection migration after rebinding the edge's UDP socket. The cloud follows the edge to its new port, and both the log and agent requests keep working.
- Pure tests (also under Miri) cover framing (round trip, compressed, oversized, malformed) and stream tags.
- Mutation checks: accepting any certificate fails both pinning tests. Applying agent requests as human actions fails the token test.

**Negative / follow-up**

- `penumbrad` does not expose sync yet (`--sync-listen` / `--sync-connect`). There is no automatic reconnection; callers use `EdgeSync::closed` and reconnect themselves.
- Domain payloads are JSON, so entries are tens to hundreds of bytes instead of the design's "tens of bytes".
- The VFS cannot be replicated over the network yet. Its state is not deserializable, and blob contents are skipped by serde, so they would have to travel as bulk data.
- The resync test checks that the log continues after a resync. The lag-triggered path shares the same code but is not forced in a test.
- Nodes outside a 1:1 edge–cloud pairing, conflict resolution and Merkle verification are `feat/merkle-hlc-sync`. ADR-0016 stays Proposed for offload and the user-space network stack.
