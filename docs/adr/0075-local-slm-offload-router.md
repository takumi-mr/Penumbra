# ADR-0075: Local SLM offload router for single-capability exploration and syntax checking

- **Status:** Accepted
- **Date:** 2026-12-02
- **Related:** ADR-0001 (macaroon capabilities), ADR-0002 (side-effect levels), ADR-0008 (MCP router and pinned meta-tools), ADR-0048 (injected `Clock`), `architecture_docs_part1.md` §3 and §4.3, `TODO.md` `feat/local-slm-offload`

## Context

`architecture_docs_part1.md` §4.3 calls for two cooperating latency and context-window mitigations inside `McpRouter`:

1. Keep the system prompt and pinned meta-tools fixed at the head of `tools/list` so the cloud LLM's KV cache stays warm while detailed tool schemas can be fetched on demand.
2. Offload repetitive exploration and syntax checking within a single capability scope to a lightweight local Small Language Model (SLM), avoiding cloud round-trip latency (RTT) and keeping intermediate trial-and-error turns out of the cloud context window.

Local SLMs have weaker reasoning and weaker prompt-injection resistance than frontier models, so giving them the caller's full token or allowing multi-capability / irreversible execution would violate Invariants §0.1 and §0.4.

## Decision

**Pure single-capability delegation and routing (`penumbra_mcp::slm`).**

- `SlmOffloadPolicy` defines hard bounds for local offload: `max_steps` (capped at `HARD_MAX_SLM_STEPS = 32`), `max_allowed_tools` (default 2, never wildcard `"*"`), `max_ttl_ms`, and `allow_reversible_drafts` (default `false`, meaning `ReadOnly` only; `Irreversible` is unconditionally rejected).
- `plan_offload(parent_token, request, policy, now_ms)` is a pure, Miri-verified function that decides `RouteDecision::LocalSlm` vs. `RouteDecision::EscalateToCloud`.
  - When eligible, it derives a narrower `CapabilityToken` via `CapabilityToken::attenuate` (no root secret required) chaining:
    1. `Caveat::BoundSubject("local-slm:<caller>")`,
    2. `Caveat::MaxSideEffect` (`ReadOnly` for exploration, or at most `Reversible` when `allow_reversible_drafts` is enabled),
    3. `Caveat::AllowedActions` restricted to the explicit non-wildcard tool allowlist,
    4. `Caveat::ResourcePrefix` narrowed to the requested sub-path when specified,
    5. `Caveat::ExpiresAtMs` shortened to `min(parent_expiry, now_ms + max_ttl_ms)`, and
    6. `Caveat::MaxEffectBudget` bounded to `0` for `ReadOnly` or `min(parent_budget, max_steps)` for `Reversible`.
  - Requests that ask for wildcard `"*"`, exceed `max_allowed_tools` or `max_steps`, or require `Irreversible` side effects are never executed locally; `plan_offload` returns `RouteDecision::EscalateToCloud` with a deterministic reason.

**Pluggable, pure syntax and tool-argument checking (`penumbra_mcp::syntax`).**

- `SyntaxChecker` is a synchronous, pure trait returning `SyntaxReport { valid, language, diagnostics }`.
- `BuiltinSyntaxChecker` ships in `penumbra_mcp` with zero C or external dependencies (fully Miri-compatible):
  - exact JSON syntax validation with 1-based line and column diagnostics,
  - JSON Schema argument validation against `McpToolSpec::input_schema` (`type`, `required`, `additionalProperties`, `enum`, numeric/string/array bounds), and
  - lexical delimiter, string-literal, and comment balance checking (`{}` / `()` / `[]`, unterminated strings and block comments) for source files (`.rs`, `.wgsl`, `.proto`, `.toml`, `.js`, `.ts`).
- Callers with richer parsers (such as Tree-sitter in `penumbra_vfs`) can supply a custom `Arc<dyn SyntaxChecker>` without coupling `penumbra_mcp` to sibling domain crates (preserving ADR-0033 layering).

**Bounded local SLM execution loop and `McpRouter` integration.**

- `LocalSlmBackend` abstracts the local inference engine (`next_directive(&SlmStepInput) -> Result<SlmDirective, String>`). Each step receives only the goal, bounded turn history, and the tools permitted by **both** the attenuated SLM token and current `#[guard]` state.
- Directives are `CallTool`, `CheckSyntax`, `Complete`, and `Escalate`. Tool calls validate arguments against the tool's `input_schema` via `SyntaxChecker` before dispatching through `OsCoreStore::dispatch_agent` under the attenuated SLM token, so cryptographic capability verification and `ShadowBranch` isolation still apply on every step.
- `McpRouter::new(store)` keeps existing behavior unchanged when no SLM router is attached. `McpRouter::with_local_slm(...)` pins three additional immutable meta-tools at the head of `tools/list` (`os.describe_tool`, `os.check_syntax`, `os.offload_local_slm`) and supports optional compact dynamic tool listings (`compact_tool_schemas`) paired with on-demand `os.describe_tool` lookup.

Rejected alternatives:

- **Embed an inference runtime (`llama.cpp`, `candle`, ONNX) directly into `penumbra_mcp`.** Pulls heavy C++/GPU dependencies into the runtime layer, breaks Miri and `unsafe_code = "forbid"`, and violates ADR-0033 crate layering. Inference engines belong behind `LocalSlmBackend` (in a sandboxed worker or IPC service).
- **Execute SLM tool calls directly on snapshots or bypass `OsCoreStore::dispatch_agent`.** Bypasses `CapabilityAuthority::verify`, audit events, and `ShadowBranch` isolation.
- **Pass the caller's un-attenuated `CapabilityToken` to the local loop.** Violates Invariant §0.1; a prompt-injected SLM could invoke unrelated or irreversible tools permitted to the parent agent.

## Consequences

**Positive**

- Iterative local exploration and syntax/schema validation complete in-process with zero cloud RTT, returning a single structured summary (`SlmRunReport`) to the caller.
- Even a compromised or hallucinating local SLM is cryptographically confined to the attenuated single-capability token, bounded step count, and `ReadOnly` / `ShadowBranch` boundary.
- Pinned meta-tool ordering stays invariant across state transitions, preserving KV-cache prefixes, while `compact_tool_schemas` + `os.describe_tool` lets large domains load full schemas on demand.
- All routing, token attenuation, syntax checking, and schema validation logic is pure Rust and runs under Miri.

**Negative / follow-up**

- Connecting a real local model server (over `penumbra_ipc` or a sandboxed Wasm/microVM worker) is follow-up work; `penumbra_mcp` provides the router, policy enforcement, syntax checker, and `LocalSlmBackend` contract.
- `BuiltinSyntaxChecker`'s source-code mode checks lexical structure (delimiters, strings, comments) rather than full language grammars; wiring `penumbra_vfs`'s Tree-sitter parser as a `SyntaxChecker` in `penumbrad` is a natural follow-up.
