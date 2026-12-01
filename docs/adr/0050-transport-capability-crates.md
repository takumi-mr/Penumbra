# ADR-0050: Reach the network only through a granted transport, with the host sockets in a platform crate

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0010 / ADR-0036 (approval console), ADR-0045 (QUIC state sync), ADR-0046 (PID 1 image), ADR-0047 (platform boundary; this is `refactor/transport-boundary`), ADR-0048 / ADR-0049 (injected environment and storage)

## Context

ADR-0047 lists host sockets in upper layers as the last transitional exception. Three crates opened them directly:

- `penumbra_console` used tokio `TcpListener` and `TcpStream`.
- The L7 gateway in `penumbra_net` used `TcpListener` for clients and `TcpStream` for the upstream.
- `penumbra_sync` used `quinn::Endpoint::client` and `quinn::Endpoint::server`, which open UDP sockets themselves. It also used `Endpoint::rebind(std::net::UdpSocket)`.

So any of these crates could open any socket, and the tests had no OS-free way to exercise them. In Milestone 5 the network comes from a user-space stack, not from host sockets.

## Decision

- **`penumbra_transport` (new crate, network traits).**
  - `StreamNetwork` provides `listen(addr)` and `connect(addr)`. `StreamListener` provides `local_addr()` and `accept()`.
  - Streams are `BoxedStream = Box<dyn ByteStream>`, where `ByteStream` is tokio's `AsyncRead + AsyncWrite + Send + Unpin`.
  - The methods return boxed futures, so the traits work as `dyn` without `async-trait`.
  - `memory::MemoryNetwork` is an in-process implementation that uses no OS:
    - each address has a queue of `tokio::io::duplex` pairs;
    - ephemeral ports start at 49152;
    - binding an address twice, or connecting to nothing, fails as it would with real sockets;
    - separate instances are isolated from each other.
  - **`quic` feature:** `quic::DatagramNetwork::bind_quic_socket(addr)` returns a `QuicSocket { socket: Arc<dyn quinn::AsyncUdpSocket>, runtime: Arc<dyn quinn::Runtime> }`. The crate depends on quinn only through this feature.
- **`penumbra_hal_net` (new platform crate, host backend).**
  - `HostNetwork` implements `StreamNetwork` with tokio TCP.
  - With the `quic` feature (on by default), it also implements `DatagramNetwork`: a `std::net::UdpSocket` wrapped by `quinn::TokioRuntime`.
  - `penumbrad` uses it with `default-features = false`, so quinn stays out of its build and out of the PID 1 image.
  - It is a separate crate from `penumbra_hal`. Pulling tokio and quinn into the HAL would break its rule against async runtimes, and the PID 1 image needs the HAL without the network stack.
- **Callers take the network at startup.**
  - Console: `ApprovalConsoleServer::bind(network, addr, ..)` and `run_console_client(network, addr, ..)`. The loopback-only check runs before the network is touched.
  - Gateway: `GatewayConfig { network: Arc<dyn StreamNetwork>, .. }`, used both for listening and for the upstream connection.
  - Sync:
    - `EdgeSync::connect(network: Arc<dyn DatagramNetwork>, ..)` and `CloudListener::bind(network, ..)` build their endpoints with `quinn::Endpoint::new_with_abstract_socket`.
    - `EdgeSync::rebind(addr)` opens a new socket through the same network and calls `rebind_abstract`.
  - `penumbrad` and the tests pass `penumbra_hal_net::HostNetwork`.
- **CI.**
  - `check-core-purity.sh` adds `penumbra_hal_net` to the platform crates.
  - It adds layering rules: the transport has no `penumbra_*` dependencies, `penumbra_hal_net` builds only on the transport, and nothing but `penumbrad` and tests may use `penumbra_hal_net`.
  - It rejects host socket use in the `src/` of non-platform crates: `tokio::net`, `std::net::{TcpListener, TcpStream, UdpSocket}`, and `Endpoint::client(`/`Endpoint::server(`. Comments and tests are not checked.

Rejected alternatives:

- **Network backends inside `penumbra_hal`.** This would break the HAL's no-async-runtime rule, and it would force the network stack into every HAL user.
- **Making `penumbra_sync` generic over a socket type.** This would make every caller and type generic. The trait objects cost one indirection per accept or connect, not per packet; quinn already uses `dyn AsyncUdpSocket` internally.
- **An in-memory QUIC datagram network now.** This needs a full `AsyncUdpSocket` and `UdpPoller` implementation. The sync tests keep using loopback sockets through `HostNetwork`, and the trait leaves room for an in-memory version later.
- **Keeping `Endpoint::rebind(std::net::UdpSocket)` in the public API.** That lets callers hand in arbitrary host sockets, which bypasses the granted network.

## Consequences

**Positive**

- The console, the gateway and sync can reach only the network they are given, and CI keeps host sockets inside the platform crates. This closes the last host-access exception listed in ADR-0047.
- Console tests now run with no OS sockets, using `MemoryNetwork` for authentication and isolation.
- The transport crate and the host backend have their own tests.
- The PID 1 image does not gain quinn.

**Negative**

- These are breaking API changes: `ApprovalConsoleServer::bind`, `run_console_client`, `GatewayConfig`, `EdgeSync::connect`, `EdgeSync::rebind` and `CloudListener::bind`. All call sites are updated.
- `run_console_client` now needs a socket address, not a host name, because name resolution is not part of the transport.
- Two crates are added to the workspace. No external dependencies are added: tokio and quinn were already there.
- The sync tests still use loopback UDP.
