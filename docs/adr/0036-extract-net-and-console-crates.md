# ADR-0036: Extract the network gateway and approval console crates

- **Status:** Accepted
- **Date:** 2026-12-01
- **Related:** ADR-0030, ADR-0033 (left both modules out of scope), ADR-0034, ADR-0035, ADR-0010, ADR-0031, ADR-0016

## Context

After ADR-0033 and ADR-0035, `os_core_runtime` still contained two library modules next to its `main.rs`:

- `l7_gateway` (ADR-0031): TLS termination and capability checks on gRPC and HTTP traffic. It depends on hyper, rustls and the other HTTP stack crates, and nothing else in the workspace uses them. The M4 work on QUIC and gRPC sync (ADR-0016) will add more network code of the same kind.
- `approval_console` (ADR-0010): a loopback TCP front end for reviewing and approving `ShadowBranch` changes. `TODO.md` left open whether it belongs in a binary crate or a crate of its own.

Seven Miri tests (the console parser, the pure gateway tests and one capability test) were still checked only by `task miri-full` and CI.

## Decision

- **`penumbra_net`** (`crates/net/`): the L7 gateway, including its pure modules (`proto`, `wire`, `policy`, `mcp_gen`) and the `hyper` / `rustls` module (`gateway`). It depends on the core crates and the HTTP stack. It must not depend on the store, the UI, the GPU or any other runtime-layer crate. M4 network code goes here.
- **`penumbra_console`** (`crates/console/`): the approval console, as a crate of its own. It is a human-facing front end, so it does not belong in `penumbra_mcp`. It depends on the core crates and `penumbra_store` only, and must not depend on the HTTP stack, the UI or the wasm, vfs and mcp crates. The binary only wires it up.
- **Facade.** `os_core_runtime` re-exports them as `l7_gateway` and `approval_console`. It drops the HTTP-stack, `imbl`, `hex`, `uuid`, `thiserror` and `base64` dependencies, and keeps `serde`, `serde_json`, `os_ui_macros` and `wasmtime` as dev-dependencies for its integration tests.
- **Tests move with the code:** the pure and the runtime gateway tests into `penumbra_net/tests`, the console parser test into `penumbra_console/tests`, and the capability tamper test from `core_integration` into `penumbra_capability/tests`.
- **`task miri` covers both crates.** With this change every test that Miri executes lives in a crate that `task miri` covers, so `task miri` and the CI job run the same Miri tests. `miri-full` stays as the CI-identical gate and still compiles the cross-crate integration binary under Miri, where its tests are ignored.
- **Layering check.** `check-core-purity.sh` now covers 12 crates and adds the rules for these two, and forbids all other crates from depending on them.

Rejected alternatives:

- **Put the console into `bins/penumbrad`:** its pure parsing and formatting code could then only be checked through the binary, which links everything.
- **Fold the gateway into `penumbra_mcp`:** it would make the MCP router link hyper and rustls, and the router has no use for them.

## Consequences

- `os_core_runtime` now contains only `main.rs`, the facade and the cross-crate integration tests. Removing it is the last planned step, `refactor/remove-runtime-facade`.
- The two new crates can be built and tested without compiling the compositor, wasmtime or the rest of the runtime.
- Miri covers 55 tests in light crates. The two `penumbra_net` runtime tests and four `vfs_runtime` tests are still ignored under Miri because they use tokio sockets and the disk.
- `penumbra_console` depends on `penumbra_store`, so it pulls in the store's rayon and arc-swap. This is a deliberate one-way dependency on the runtime layer.
- The number of tests is unchanged (94).
