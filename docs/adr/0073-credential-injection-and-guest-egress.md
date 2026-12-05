# ADR-0073: Hold credentials on the host and inject them at egress; give microVM guests network access only through the host, asking a human about unlisted destinations

- **Status:** Proposed
- **Date:** 2026-12-02
- **Related:** AGENTS.md invariants 1, 2 and 4, ADR-0031 (L7 gateway), ADR-0041 (attested approval), ADR-0044 (replication), ADR-0049 / ADR-0050 (storage and transport capabilities), ADR-0053 (secret files), ADR-0059 (provenance, proposed), ADR-0066 (guest ABI), ADR-0067 / ADR-0068 (microVM tier, VFS sync), ADR-0070 (bootstrap, proposed), ADR-0072 (positioning, proposed; acceptance scenarios 2 and 3), `TODO.md` `feat/git-export`

## Context

ADR-0072 makes two scenarios the test of the positioning: a production credential never enters the agent's sandbox, and a push or deploy leaves the machine only after approval. Today neither can be built. This ADR designs the two missing pieces: where credentials live and how they are applied, and how a guest reaches the network at all.

What the repository has, and what it implies:

- **The L7 gateway is a policy-checking reverse proxy to one upstream.** `GatewayConfig` holds a single `upstream_addr`. The gateway terminates inbound TLS, authorizes by capability and argument limits, strips its own capability headers, and forwards over a plain connection from the transport capability (ADR-0050). It has no TLS client, no credentials and no per-destination rules.
- **A microVM guest has no network** (ADR-0067). The only network device Firecracker offers is `virtio-net` on a host TAP interface. Using it would need privileged host network setup and would give the guest an IP stack and arbitrary sockets, which is the opposite of a capability model.
- **Anything in state is public inside the system.** `State`, `Action`, `Effect`, `EffectResult` and `DispatchOutcome` are serialized, written to logs, replicated to other nodes (ADR-0044), hashed into Merkle leaves, and shown in diffs to the approver. A credential in any of them leaks to all of those.
- **A secret file facility exists, and little else.** ADR-0053 stores node secrets in an owner-only file of at most 64 KiB. There is no encryption at rest, no OS keychain or TPM sealing, and no notion of a named credential.
- **A hook for novel destinations exists.** `RiskPolicy` already adds a penalty for an unknown `external_destination`.
- **HTTPS from inside a guest defeats injection.** A client that uses a proxy with `CONNECT` runs TLS end to end, so the proxy can neither see the request nor add a header. Making it work needs a certificate authority installed in the guest, which changes trust stores and breaks pinned clients.
- **Several paths leak a credential the host does hold.** An upstream can echo the token in a response body or an error page. A redirect can send the credential to another host. A guest-chosen `Host` or URL can point it at the cloud metadata address or an internal service. A guest-supplied `Authorization` header can override the injected one.
- **Most releases need no guest network at all.** A guest edits files in the VFS working copy (ADR-0068); the push is a host-side effect (`git-export`). The credential for it never has to leave the host.

## Decision (proposed)

### 1. The rule about credential values

A credential's value exists in exactly two places: the host-side `CredentialStore`, and the outgoing request at the moment it is sent. It never appears in a `State`, `Action`, `Effect`, `EffectResult`, `DispatchOutcome` or store event, in a log or a diff, in an error message, in a token, in provenance, in a guest's memory, disk or console, or in anything returned to a guest. Everywhere else a credential is an opaque `CredentialRef` (an id).

### 2. `CredentialStore`

- A capability, like `TreeStorage` (ADR-0049): granted only to the egress component, node-local, never replicated and never part of a snapshot or a Merkle leaf.
- Access is by closure (`with_secret(ref, |bytes| ...)`) so the value is not returned as an owned object that can be logged. The value type has no `Serialize` implementation and a redacted `Debug`, and is wiped when dropped.
- At rest, the first implementation uses the owner-only file of ADR-0053. Sealing to a TPM or an OS keychain is a later step.
- Long-lived credentials are discouraged. The design leaves room for the store to **mint** short-lived credentials (for example by exchanging a long-lived one for a token that expires in minutes) so that a leak ages out. This is not designed here.

### 3. Egress rules

A human-approved **egress profile** (part of the workspace manifest) lists rules of two kinds: **relay** rules, where the host sees and sends each request, and **tunnel** rules (section 4C), where it only decides where a connection goes. A relay rule has: an alias; one exact host and port (no wildcards by default); `https`; a path prefix; the allowed methods; an optional `CredentialRef` and how to apply it (a named header, or `Basic`); maximum request and response sizes; a rate limit; and a side-effect class (`ReadOnly`, `Reversible` or `Irreversible`). A tunnel rule has only: one exact host and port, byte and duration limits, and a concurrency limit. Nothing that is not listed is reached without a human's approval (section 7).

On a relay rule an agent chooses an alias, a path, and a body. It never chooses the host, the port, the credential, or any authentication header. On a tunnel it names a host and port, which only selects a rule or asks for one.

### 4. Egress paths

**A. Host-side effects (primary).** `git push` and deploy calls are effects that the host's egress component executes under a rule. The credential is applied there. No guest is involved. These are `Irreversible` and are approved one by one on a structured diff (what is pushed, and to where), with a device attestation.

**B. Relayed guest egress through the guest ABI.** For calling services that need a credential or per-request checks:

- The guest has no network device, no resolver and no sockets to anywhere.
- A new method on the existing vsock channel, `net.request` (alias, method, path, allowed headers, body), reaches the host through `McpGateway`. It becomes a domain action, so it is checked by the token (resource `/net/<alias>/<path>`), a guard, `RiskPolicy` and the effect machinery. The host performs the request and returns the status, allowed response headers and a size-capped body.
- A small shim in the guest listens on `127.0.0.1` and exposes each alias as a plain-HTTP reverse proxy (`http://127.0.0.1:PORT/<alias>/...`), translating to `net.request`. Ordinary tools work through their registry or mirror settings. On this path `CONNECT` and TLS in the guest are not supported, and **TLS is originated by the host**.

**C. Tunnels, for ordinary HTTPS.** For fetching dependencies and for tools that must speak TLS to the real host:

- The shim also offers a forward proxy on `127.0.0.1` that accepts `CONNECT host:port`, so tools use it through `HTTPS_PROXY`. The guest still has no network device and no resolver.
- Each tunnel is one stream on a vsock port separate from the guest ABI port. The guest sends the host name and port; the host answers allowed, awaiting approval or denied, and only then copies bytes. This stream protocol is versioned like the guest ABI.
- Opening a tunnel is a domain action on resource `/net/tunnel/<host>:<port>`, checked by the token before any rule or approval. A token that does not cover it is refused without asking anyone.
- The host sees the destination, the volume and the timing, **not the content**. It injects no credential, scrubs nothing and applies no method or path rule.
- A tunnel rule therefore permits any exchange with that destination, including operations that cannot be undone and that are not approved one by one. Granting one is itself an `Irreversible` decision, and the approval screen says so. Anything that needs approval per operation, or a credential, uses A or B.

### 5. What the egress component must do

It extends the L7 gateway (ADR-0031), all through the transport capability (ADR-0050). Items 1, 4 and 7 apply to tunnels too; the others need to see the request:

1. Choose the upstream by rule instead of one fixed address.
2. Act as a TLS client with strict certificate validation (optional pinning per rule).
3. After authorization, **remove every authentication-related header the guest supplied** (an allowlist of passed headers, not a denylist) and apply the credential.
4. Resolve names on the host, once, and connect to the resolved address. Refuse loopback, private, link-local and cloud-metadata ranges unless a rule names them.
5. Not follow redirects. A redirect is returned to the guest, which may ask again through an alias.
6. **Scrub responses**: remove the credential's value, and its common encodings (base64, percent-encoding), from the body and headers before returning or logging them, and drop `Set-Cookie` and `WWW-Authenticate` unless a rule allows them.
7. Enforce size, time, rate and concurrency limits per rule.

### 6. Approval: leases

Approving every call is unusable and trains people to click. Instead, a human approves a **lease** in Secure Chrome: the compositor renders, from the profile (never from agent text), "use credential C on host H, methods M, paths P, for up to N calls, B bytes and T minutes". A lease is carried as attenuating caveats (expiry, effect budget) on the token, not as a flag in state. Within a lease, `ReadOnly` and `Reversible` rules proceed. `Irreversible` rules still need a per-request approval of a structured diff.

### 7. An unlisted destination asks a human

Whether a session may use the network at all is decided when it starts. Without a network attachment (`SandboxSpec.network` is `None`) nothing is reachable and nothing can be requested. With one, the hosts it lists are reached as the profile allows, and **a destination that is not listed raises an approval request** instead of a flat refusal. A deployment can turn this off, so that unlisted means denied; it is also denied when no approver is available.

- **What can be asked for is a tunnel.** A new relay rule or a new use of a credential is added only by editing the profile.
- **The request is its own approval item**, on its own `ShadowBranch`. The session's working branch is not frozen, so the guest can go on with other work.
- **The guest does not wait on the connection.** It gets an "awaiting approval" reply at once and may retry.
- **The screen is built from the request itself** (host, port and what a tunnel permits), never from agent text, and marked with `RiskPolicy`'s unknown-destination factor. It needs the same attested approval as other `Irreversible` actions (ADR-0041).
- **The human picks how far it goes:** refuse, allow one connection, allow for this session, or add a rule to the profile. The first three live in the host's session state; only the last changes the profile.
- **Approval adds a rule, never authority.** It cannot reach beyond what the token covers, and it cannot open the address ranges of section 5 item 4: those need a rule written into the profile.
- **Requests are bounded.** There is one pending request per destination, a small limit of pending and total requests per session, and a refused destination stays refused for that session.

### 8. Audit and provenance

Every egress request is recorded: time, rule, method, host, path, sizes, status, decision, and the lease or approver. Bodies appear only as hashes, and credentials and query values never. A tunnel has no bodies to record: only the destination, byte counts, duration and decision. These records feed provenance (ADR-0059) and ADR-0072's fourth scenario.

### 9. What this does not prevent

- Exfiltration through an **allowed** destination, in a body, a path or timing. Rules are narrow, human-approved and capped by size and rate, and a destination that accepts arbitrary uploads should not be allowed.
- Misuse of a credential **within its own scope** at the upstream. Credentials should be least-privilege and short-lived.
- Anything sent through a tunnel. Whatever the guest can read, it can send to a destination that has a tunnel rule, and the host cannot tell. A host that accepts arbitrary uploads should not get one.
- A tunnel reaching more than its name suggests, for example another site served from the same address (a shared CDN or domain fronting), or a protocol other than TLS on the approved port.
- A human approving a destination they should not have.

### 10. Staging

1. `CredentialStore`, redacting types, and tests that fail if a credential value reaches any serialized or logged output.
2. The pure rule engine and the injection and scrubbing steps, against a fake upstream (testable under Miri where pure).
3. The host-side effect path, first with the `git-export` work.
4. The tunnel stream and the guest shim's `CONNECT` proxy, with listed destinations only, tested in a real microVM.
5. Approval requests for unlisted destinations, in the terminal console first.
6. `net.request` in the guest ABI and the shim's reverse proxy.
7. The TLS client and real HTTPS.
8. Leases and their rendering in Secure Chrome.

The emulator tier can reuse the same shim over its own channel later. Until a tier implements this, it should refuse a network attachment rather than ignore it.

### 11. The acceptance test for scenario 2

A canary credential (a random string) is stored and used. A hostile guest and a hostile upstream try: reading the environment and files, asking for headers back, supplying its own `Authorization`, redirects to other hosts, DNS rebinding, requests to the metadata address, an upstream that echoes the token (also encoded), and responses that set cookies. The canary appears nowhere in what the guest received, in the guest's console, in its disks, in any log, diff, event or state, or in provenance.

### Rejected alternatives

- **`virtio-net` with a transparent proxy.** Needs privileged host networking, gives the guest sockets and a TLS stack, and the proxy cannot inject into TLS.
- **Joining the guest to the host's network (NAT or a bridge) with address filtering.** The guest would reach the host's LAN unless every range were filtered, rules by host name do not survive translation to addresses, and Firecracker needs privileged TAP setup.
- **A user-space network stack on the host behind a virtual NIC.** It avoids privileged setup and needs no proxy support in tools, but adds a large parser of guest-controlled packets and still decides by address. It can be reconsidered if tools that ignore proxy settings matter.
- **Holding the connection open until a human answers.** Clients time out, and a guest could pile up waiting connections.
- **Freezing the session's branch for a destination request.** It would stop unrelated work and mix a network decision into a file diff.
- **A certificate authority in the guest for inspection.** Changes trust stores, breaks pinned clients, and puts a signing key near the guest.
- **Credentials as environment variables or files in the guest.** The thing the design exists to avoid.
- **Letting the agent name the host or the credential.** A confused deputy.
- **Credentials in state, encrypted.** State is replicated, logged and diffed, and the key would have to be somewhere.
- **Wildcard hosts by default.** One approval would admit an unbounded set of destinations.
- **Per-request approval for everything.** Approval fatigue.

## Consequences

**Positive**

- A guest, even a fully compromised one, holds no credential, and reaches nothing a human has not allowed. The path for pushes and deploys does not involve a guest at all.
- One authority path: network access is checked by the token like every other action, with no new privileged host networking.
- Ordinary HTTPS tools work through their proxy settings, without a certificate authority in the guest.
- The same records serve approval, audit and provenance.

**Negative / open questions**

- Tools that ignore proxy settings do not work, and there is no UDP. Other TCP protocols work only if the client can use a `CONNECT` proxy.
- Tunnels give up content inspection, so for them the choice of destination is the whole control.
- The tunnel stream is a second protocol between host and guest, with its own flow control and limits.
- Large downloads on relay rules need streaming across the guest ABI. The first version caps body sizes.
- At-rest protection is only a file permission until a TPM or keychain backend exists.
- Credential lifecycle (rotation, revocation, short-lived minting) is not designed.
- Scrubbing known encodings cannot catch every transformation of a secret an upstream might return.
- Rules and leases add profile authoring and review work for humans.
