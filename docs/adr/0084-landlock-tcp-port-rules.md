# ADR-0084: Restrict TCP bind and connect to allowed ports with Landlock ABI v4

- **Status:** Accepted
- **Date:** 2026-12-03
- **Related:** ADR-0040 (host syscall lockdown), ADR-0043 (KMS session lockdown), ADR-0046 (PID 1 image), ADR-0050 (transport capability), `TODO.md` `feat/syscall-lockdown`

## Context

ADR-0040 locks `penumbrad` down with Landlock (file system) and a seccomp denylist. The denylist allows `AF_INET` and `AF_INET6` sockets, so after lockdown the process can still listen on any TCP port and connect to any host and port. Code-level boundaries (ADR-0050) keep sockets in the platform crates, but a bug or a compromised dependency could still open a TCP connection.

Landlock ABI v4 (Linux 6.7) can restrict TCP `bind` and `connect` by port. `penumbrad` uses TCP only for the approval console. `--mcp-stdio` and the sync modes listen on `--approval-addr` (by default `127.0.0.1:0`, an ephemeral port), and `--approve-console <addr>` connects to it. The QUIC sync uses UDP, which Landlock does not cover.

## Decision

- **`LockdownPolicy` gains `tcp_bind_ports` and `tcp_connect_ports`.** Both are empty by default, which means every TCP `bind` and `connect` is denied. Port `0` in `tcp_bind_ports` allows binding an ephemeral port.
- **A separate Landlock ruleset for the network.** It handles `BindTcp` and `ConnectTcp` and is stacked after the file system ruleset. Its result is reported on its own as `LockdownReport::landlock_net`, so an older kernel's missing network rules show up in the report. `is_fully_enforced` now also requires `landlock_net == FullyEnforced`.
- **`strict` does not require it.** `strict` still requires ABI v3 for the file system (ADR-0040). Requiring v4 would refuse to start on Linux 6.1 to 6.6, including the hardware checked in ADR-0043. On those kernels the network ruleset is `NotEnforced` and is logged as a partial lockdown.
- **`penumbrad` allows only the approval console's port.**
  - `--mcp-stdio` and the sync modes allow binding the `--approval-addr` port.
  - `--approve-console <addr>` allows connecting to that port.
  - Every other mode (the boot demo, `--interactive`, `--kms`, PID 1) allows no TCP.
  - An address without a port is refused before startup.
- **The PID 1 image check requires `landlock_net=FullyEnforced`.** Its kernel is newer than 6.7.

Rejected alternatives:

- **One ruleset for the file system and the network.** It reports a single status, so a kernel without network rules looks the same as one missing some newer file system right.
- **seccomp argument filtering on `connect` and `bind`.** The address sits behind a pointer, which seccomp cannot inspect.
- **Restricting by address as well as port.** Landlock v4 matches only ports. The approval console already binds to loopback by default.

## Consequences

- After lockdown, a bug or compromised dependency in `penumbrad` cannot open a TCP listener or reach a TCP port the mode does not use, on Linux 6.7 and later.
- UDP is not restricted, so QUIC sync and any other UDP use rely on the seccomp denylist and the code boundaries.
- A future mode that uses TCP (for example a Git remote from ADR-0082, once `penumbrad` wires it) must add its ports to the policy, or its connections are refused with `EACCES`.
- The lockdown enforcement test checks allowed and denied ports on Linux 6.7 and later. On older kernels it checks only that the report says `NotEnforced`.
