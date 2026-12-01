#!/usr/bin/env bash
# Verify the crate dependency layering (ADR-0030, ADR-0033, ADR-0035, ADR-0036, ADR-0040, ADR-0041, ADR-0042, ADR-0045).
#
#   penumbra_capability <- penumbra_core <- penumbra_store <- {penumbra_demo, penumbra_vfs, penumbra_wasm, penumbra_mcp} <- penumbrad
#   penumbra_core <- penumbra_scene <- penumbra_compositor <- penumbra_shell <- penumbrad
#   penumbra_capability <- penumbra_net <- penumbrad
#   penumbra_store <- penumbra_console <- penumbrad
#   penumbra_store <- penumbra_sync  (edge-cloud QUIC sync; ADR-0045)
#   penumbra_lockdown <- penumbrad  (host syscall lockdown, no penumbra_* dependencies; ADR-0040)
#   penumbra_capability <- penumbra_hal <- {penumbra_shell, penumbrad}  (hardware: signers, KMS, input; ADR-0041, ADR-0042)
#
# - Pure core crates must not (transitively) depend on async runtimes,
#   parallel runtimes or rendering stacks.
# - Runtime-layer crates must not depend on rendering / HTTP stacks, on
#   their siblings, or on anything above them.
# - penumbra_scene is GPU- and runtime-free (core + taffy only); the
#   compositor and shell must not reach into the wasm / vfs / mcp crates.
# Usage: bash .github/scripts/check-core-purity.sh
set -euo pipefail

PURE_FORBIDDEN="tokio tokio-util rayon arc-swap wasmtime wgpu winit taffy tracing-subscriber"
UPPER_LAYERS="penumbra_sync penumbra_hal penumbra_lockdown penumbra_store penumbra_demo penumbra_vfs penumbra_wasm penumbra_mcp penumbra_scene penumbra_compositor penumbra_shell penumbra_net penumbra_console penumbrad"
RUNTIME_FORBIDDEN="wgpu winit taffy hyper rustls tracing-subscriber penumbra_sync penumbra_hal penumbra_lockdown penumbra_scene penumbra_compositor penumbra_shell penumbra_net penumbra_console penumbrad"
SCENE_FORBIDDEN="penumbra_sync penumbra_hal penumbra_lockdown tokio tokio-util rayon arc-swap wasmtime wgpu winit hyper rustls tracing-subscriber penumbra_store penumbra_demo penumbra_vfs penumbra_wasm penumbra_mcp penumbra_compositor penumbra_shell penumbra_net penumbra_console penumbrad"
UI_FORBIDDEN="penumbra_sync penumbra_hal penumbra_lockdown wasmtime hyper rustls tracing-subscriber penumbra_vfs penumbra_wasm penumbra_mcp penumbra_net penumbra_console penumbrad"
NET_FORBIDDEN="penumbra_sync penumbra_hal penumbra_lockdown rayon arc-swap wasmtime wgpu winit taffy tracing-subscriber penumbra_store penumbra_demo penumbra_vfs penumbra_wasm penumbra_mcp penumbra_scene penumbra_compositor penumbra_shell penumbra_console penumbrad"
CONSOLE_FORBIDDEN="penumbra_sync penumbra_hal penumbra_lockdown wasmtime wgpu winit taffy hyper rustls tracing-subscriber penumbra_demo penumbra_vfs penumbra_wasm penumbra_mcp penumbra_scene penumbra_compositor penumbra_shell penumbra_net penumbrad"

# The lockdown layer is synchronous and runs before any thread starts: no async /
# parallel runtimes, no rendering or network stacks, and no penumbra_* crates.
LOCKDOWN_FORBIDDEN="$PURE_FORBIDDEN hyper rustls penumbra_capability penumbra_core $UPPER_LAYERS"
LOCKDOWN_FORBIDDEN="${LOCKDOWN_FORBIDDEN/penumbra_lockdown /}"

# The HAL holds hardware access only. It builds on the pure capability layer
# (for the signer trait) and must not reach the runtime, UI or network layers.
HAL_FORBIDDEN="$PURE_FORBIDDEN hyper rustls penumbra_core $UPPER_LAYERS"
HAL_FORBIDDEN="${HAL_FORBIDDEN/penumbra_hal /}"

# The shell drives the display and physical input through the HAL (ADR-0042);
# the compositor stays device-independent.
SHELL_FORBIDDEN="${UI_FORBIDDEN/penumbra_hal /}"

# The sync layer joins the store to the network. It may use QUIC and TLS, but not the
# UI, sandbox, MCP, HTTP gateway, hardware or lockdown layers.
SYNC_FORBIDDEN="wasmtime wgpu winit taffy hyper tracing-subscriber penumbra_hal penumbra_lockdown penumbra_demo penumbra_vfs penumbra_wasm penumbra_mcp penumbra_scene penumbra_compositor penumbra_shell penumbra_net penumbra_console penumbrad"

# crate|space-separated forbidden packages
RULES=(
  "penumbra_capability|$PURE_FORBIDDEN $UPPER_LAYERS penumbra_core"
  "penumbra_core|$PURE_FORBIDDEN $UPPER_LAYERS"
  "penumbra_store|$RUNTIME_FORBIDDEN wasmtime penumbra_demo penumbra_vfs penumbra_wasm penumbra_mcp"
  "penumbra_demo|$RUNTIME_FORBIDDEN wasmtime penumbra_vfs penumbra_wasm penumbra_mcp"
  "penumbra_vfs|$RUNTIME_FORBIDDEN wasmtime penumbra_demo penumbra_wasm penumbra_mcp"
  "penumbra_wasm|$RUNTIME_FORBIDDEN penumbra_demo penumbra_vfs penumbra_mcp"
  "penumbra_mcp|$RUNTIME_FORBIDDEN wasmtime penumbra_demo penumbra_vfs penumbra_wasm"
  "penumbra_scene|$SCENE_FORBIDDEN"
  "penumbra_compositor|$UI_FORBIDDEN winit penumbra_demo penumbra_shell"
  "penumbra_shell|$SHELL_FORBIDDEN"
  "penumbra_net|$NET_FORBIDDEN"
  "penumbra_console|$CONSOLE_FORBIDDEN"
  "penumbra_lockdown|$LOCKDOWN_FORBIDDEN"
  "penumbra_hal|$HAL_FORBIDDEN"
  "penumbra_sync|$SYNC_FORBIDDEN"
)

status=0
for rule in "${RULES[@]}"; do
  crate="${rule%%|*}"
  forbidden="${rule#*|}"
  deps=$(cargo tree -p "$crate" -e normal --prefix none --format '{p}' | awk '{print $1}' | sort -u)
  for bad in $forbidden; do
    if grep -qx "$bad" <<<"$deps"; then
      echo "::error::$crate must not depend on '$bad' (ADR-0030 / ADR-0033 / ADR-0035 / ADR-0036 / ADR-0040 / ADR-0041 / ADR-0042 / ADR-0045). Path:"
      cargo tree -p "$crate" -e normal -i "$bad" || true
      status=1
    fi
  done
done

if [ "$status" -eq 0 ]; then
  echo "Crate layering OK: ${#RULES[@]} crates checked (pure core, runtime and UI layers)."
fi
exit "$status"
