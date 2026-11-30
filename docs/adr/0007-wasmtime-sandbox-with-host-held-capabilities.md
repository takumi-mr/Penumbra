# ADR-0007: Wasmtime sandbox with fuel limits and host-held capabilities

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** `architecture_docs_part3.md` §8, `wasm_sandbox.rs`, `AGENTS.md` §0.1

## Context

Agents will run generated code, tools and plugins. That code must not reach the host, must not run forever, and must not be able to read or forge capability tokens.

## Decision

- All guest code runs in `wasmtime`, with `consume_fuel(true)` and a per-run fuel limit. Running out of fuel traps deterministically (`WasmSandboxError::OutOfFuel`).
- One shared `Engine` compiles modules once. AOT `precompile` is supported for caching and distribution, and guests run on tokio's blocking pool.
- Guests interact only through host functions in the `os_mcp` namespace: `dispatch_action`, `read_state` and `read_last_response`. Each function bounds-checks guest memory and returns typed error codes (`HOST_RC_*`).
- The `CapabilityToken` lives only in the host-side `Store<WasmHostState>`. The host attaches it to every dispatch, and it is never written to guest linear memory.

Alternatives rejected: native plugins (no isolation) and OS processes with seccomp alone (heavier, and still risk ambient authority).

## Consequences

- An infinite loop or memory-bounds violation in a guest cannot affect the host. Malformed input gets an error code, not a crash.
- Guests cannot leak or tamper with tokens.
- Heavy trusted work (crypto, parsing) should be exposed as host functions to avoid crossing the sandbox boundary repeatedly.
- Cranelift JIT cannot run under Miri, so sandbox tests are excluded from Miri.
