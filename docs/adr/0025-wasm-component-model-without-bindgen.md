# ADR-0025: Wasm Component Model guests via a WIT world, bound without `bindgen!`

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** `crates/os_core_runtime/wit/penumbra-os.wit`, `wasm_component.rs`, `tests/wasm_component.rs`, ADR-0007, ADR-0013, `architecture_docs_part4.md` Milestone 1

## Context

The original sandbox ABI (ADR-0007) exposes core-module host functions (`os_mcp.dispatch_action(ptr, len)` and similar). Guests and the host have to hand-marshal JSON through linear memory, and every host function has to bounds-check pointers itself. Milestone 1 calls for Component Model / WIT support, so that guests built with standard tooling (`wit-bindgen`, `cargo component`) get a typed, self-describing interface.

The idiomatic host binding, `wasmtime::component::bindgen!`, emits `unsafe impl ComponentType/Lift/Lower` for WIT records, variants and enums, and `unsafe { … }` blocks for export calls. Under `unsafe_code = "forbid"` (ADR-0013) this cannot compile, and `forbid` cannot be overridden locally.

## Decision

- Enable wasmtime's `component-model` feature. The same `Engine` (fuel metering on) runs both core modules and components.
- Define the guest contract in `wit/penumbra-os.wit` (`penumbra:os@0.1.0`):
  - Interface `mcp` provides `dispatch-action(tool, args-json) -> result<tuple<bool, string>, tuple<s32, string>>` and `read-state() -> string`.
  - World `agent` imports `mcp` and exports `run() -> result<_, string>`.
  - Error codes reuse the existing `HOST_RC_*` values.
- Use **only structural built-in types** in WIT (string, bool, s32, tuple, result, and similarly option and list). These map to wasmtime's built-in safe impls. Nominal types (record, variant, enum, flags, resource) are not used.
- Bind the host **by hand** with the safe `LinkerInstance::func_wrap` and `Instance::get_typed_func`, in `WasmSandboxEngine::compile_component`, `precompile_component` and `run_component_guest`. The capability token stays in host-only state and never appears in WIT.
- Keep the core-module ABI (`run_guest`) for existing guests. New guests should target the component world.

Alternatives rejected:
- `bindgen!`: generates `unsafe` code, which is forbidden.
- Relaxing `unsafe_code` for a generated module: weakens a project-wide guarantee.
- Prebuilt binary test fixtures from a Rust guest: opaque blobs and extra toolchains in CI. Tests use hand-written component WAT instead.

## Consequences

- Guests no longer pass raw pointers. The Canonical ABI performs bounds checks, and a guest whose `realloc` returns an out-of-bounds pointer traps safely (tested).
- The WIT file and the host `func_wrap` signatures are kept in sync manually, with no compile-time check between them. A mismatch surfaces at instantiation as a link error, and the integration tests cover the contract.
- Error kinds and outcomes are encoded as codes and JSON strings rather than typed variants. This is less expressive, and can be revisited if wasmtime offers a safe derive or the lint policy changes (which would need a new ADR).
- Two guest ABIs exist until the core-module ABI is deprecated.
