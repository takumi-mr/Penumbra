# ADR-0008: MCP router with pinned meta-tools and dynamic tool filtering

- **Status:** Accepted
- **Date:** 2026-11-30
- **Related:** `architecture_docs_part1.md` §4.3, `mcp_router.rs`, ADR-0001, ADR-0006

## Context

LLM clients reach the OS over MCP (JSON-RPC 2.0). Exposing every tool wastes context and invites hallucinated calls. Changing the tool list prefix on every request invalidates the LLM's KV cache.

## Decision

- `McpRouter` is the policy enforcement point. It serves `initialize`, `tools/list`, `tools/call`, `resources/list` and `resources/read` over stdio (NDJSON) and in-process.
- `tools/list` always starts with immutable pinned meta-tools (`os.inspect_state`, `os.get_branch_diff`) to keep the KV-cache prefix stable. After those come only the domain tools that pass **both** the active token (`permits_tool`) and the current guard, evaluated against the agent's active `ShadowBranch` when one exists.
- `tools/call` parses arguments through `StateDomain::parse_mcp_call` and dispatches through the store. The router tracks the agent's active branch across calls.
- Standard JSON-RPC error codes are used (`-32601`, `-32602`, `-32700`), plus `-32001` for store errors and `-32004` for unknown resources.

## Consequences

- Agents see only the tools that are actually usable, so context stays small.
- Tool lists change as state changes (`listChanged: true`), so clients must re-list.
- The router holds no locks. Reads go through `ArcSwap` snapshots (ADR-0003).
