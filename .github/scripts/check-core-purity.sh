#!/usr/bin/env bash
# Verify the crate dependency layering (ADR-0030, ADR-0033, ADR-0035, ADR-0036, ADR-0040, ADR-0041, ADR-0042, ADR-0045)
# the platform boundary for OS binding crates (ADR-0047), injected time/randomness (ADR-0048),
# storage (ADR-0049) and transport (ADR-0050) capabilities.
#
#   penumbra_core <- penumbra_sandbox <- penumbra_wasm  (engine-neutral sandbox traits; ADR-0064)
#   {penumbra_store, penumbra_ipc} <- penumbra_guest_abi <- penumbra_wasm  (guest-to-host ABI shared by every sandbox tier; ADR-0066)
#   penumbra_guest_abi + penumbra_sandbox <- penumbra_microvm <- penumbra_vmm_firecracker  (microVM tier over a VMM-neutral interface; the Firecracker platform crate; ADR-0067)
#   penumbra_microvm <- penumbra_vmm_vfkit  (the vfkit platform crate, macOS; ADR-0099)
#   penumbra_guest_abi (no host feature) <- penumbra_guest_agent  (the guest-side init for microVMs; builds without the store; ADR-0068)
#   penumbra_capability <- penumbra_core <- penumbra_store <- {penumbra_demo, penumbra_vfs, penumbra_wasm, penumbra_mcp} <- penumbrad
#   penumbra_core <- penumbra_scene <- penumbra_compositor <- penumbra_shell <- penumbrad
#   penumbra_capability <- penumbra_net <- penumbrad
#   penumbra_store <- penumbra_console <- penumbrad
#   penumbra_store <- penumbra_sync  (edge-cloud QUIC sync; ADR-0045)
#   penumbra_lockdown <- penumbrad  (host syscall lockdown, no penumbra_* dependencies; ADR-0040)
#   penumbra_capability <- penumbra_hal <- {penumbra_shell, penumbrad}  (hardware: signers, KMS, input; ADR-0041, ADR-0042)
#   penumbra_transport <- {penumbra_console, penumbra_net, penumbra_sync, penumbra_hal_net}  (network traits; ADR-0050)
#   penumbra_transport <- penumbra_hal_net <- penumbrad  (host sockets, a platform crate; ADR-0050)
#   penumbra_git <- penumbra_vfs  (pure Git formats and Smart HTTP protocol behind the GitRemote capability; ADR-0082)
#   penumbra_ipc  (zero-copy Cap'n Proto ring, no penumbra_* or runtime dependencies; ADR-0054)
#   penumbra_sys_abi <- penumbra_hal  (no_std + alloc system ABI traits, no dependencies at all; ADR-0047, ADR-0055)
#   penumbra_ipc_codegen  (developer tool; nothing depends on it; ADR-0054)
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
UPPER_LAYERS="penumbra_git penumbra_ipc penumbra_ipc_codegen penumbra_transport penumbra_hal_net penumbra_sync penumbra_hal penumbra_lockdown penumbra_store penumbra_demo penumbra_vfs penumbra_sandbox penumbra_guest_abi penumbra_microvm penumbra_vmm_firecracker penumbra_vmm_vfkit penumbra_guest_agent penumbra_wasm penumbra_mcp penumbra_scene penumbra_compositor penumbra_shell penumbra_net penumbra_console penumbrad"
RUNTIME_FORBIDDEN="wgpu winit taffy hyper rustls tracing-subscriber penumbra_transport penumbra_hal_net penumbra_sync penumbra_hal penumbra_lockdown penumbra_scene penumbra_compositor penumbra_shell penumbra_net penumbra_console penumbrad"
SCENE_FORBIDDEN="penumbra_transport penumbra_hal_net penumbra_sync penumbra_hal penumbra_lockdown tokio tokio-util rayon arc-swap wasmtime wgpu winit hyper rustls tracing-subscriber penumbra_store penumbra_demo penumbra_vfs penumbra_wasm penumbra_mcp penumbra_compositor penumbra_shell penumbra_net penumbra_console penumbrad"
UI_FORBIDDEN="penumbra_transport penumbra_hal_net penumbra_sync penumbra_hal penumbra_lockdown wasmtime hyper rustls tracing-subscriber penumbra_vfs penumbra_wasm penumbra_mcp penumbra_net penumbra_console penumbrad"
NET_FORBIDDEN="penumbra_hal_net penumbra_sync penumbra_hal penumbra_lockdown rayon arc-swap wasmtime wgpu winit taffy tracing-subscriber penumbra_store penumbra_demo penumbra_vfs penumbra_wasm penumbra_mcp penumbra_scene penumbra_compositor penumbra_shell penumbra_console penumbrad"
CONSOLE_FORBIDDEN="penumbra_hal_net penumbra_sync penumbra_hal penumbra_lockdown wasmtime wgpu winit taffy hyper rustls tracing-subscriber penumbra_demo penumbra_vfs penumbra_wasm penumbra_mcp penumbra_scene penumbra_compositor penumbra_shell penumbra_net penumbrad"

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
SYNC_FORBIDDEN="wasmtime wgpu winit taffy hyper tracing-subscriber penumbra_hal_net penumbra_hal penumbra_lockdown penumbra_demo penumbra_vfs penumbra_sandbox penumbra_guest_abi penumbra_microvm penumbra_vmm_firecracker penumbra_vmm_vfkit penumbra_guest_agent penumbra_wasm penumbra_mcp penumbra_scene penumbra_compositor penumbra_shell penumbra_net penumbra_console penumbrad"

# The transport traits sit below every networked crate: no penumbra_* crates, no
# rendering, sandbox, HTTP or TLS stacks of their own (quinn only behind `quic`).
TRANSPORT_FORBIDDEN="$UPPER_LAYERS penumbra_capability penumbra_core rayon arc-swap wasmtime wgpu winit taffy hyper tracing-subscriber"
TRANSPORT_FORBIDDEN="${TRANSPORT_FORBIDDEN/penumbra_transport /}"

# The host network backend is a platform crate: it builds only on the transport traits.
HAL_NET_FORBIDDEN="${TRANSPORT_FORBIDDEN/penumbra_hal_net /}"

# The sandbox abstraction is engine- and runtime-free (ADR-0064): traits, specs and tier selection only.
# The Wasmtime tier (penumbra_wasm) and a future microVM tier implement it from above.
UPPER_LAYERS_NO_SANDBOX="${UPPER_LAYERS/penumbra_sandbox /}"
# The guest agent builds penumbra_guest_abi without its host feature, so it may use that crate and
# penumbra_ipc, but not the store, the core or the capability crate (ADR-0068).
UPPER_LAYERS_NO_AGENT="${UPPER_LAYERS/penumbra_guest_agent /}"
UPPER_LAYERS_NO_AGENT="${UPPER_LAYERS_NO_AGENT/penumbra_guest_abi /}"
UPPER_LAYERS_NO_AGENT="${UPPER_LAYERS_NO_AGENT/penumbra_ipc /}"

# The IPC layer is synchronous and standalone: Cap'n Proto and std atomics only, so the
# same code can run over a microkernel's shared pages (ADR-0054). Nothing may depend on
# the code generator, which pulls in capnpc.
IPC_FORBIDDEN="$PURE_FORBIDDEN $UPPER_LAYERS penumbra_capability penumbra_core hyper rustls quinn"
IPC_FORBIDDEN="${IPC_FORBIDDEN/penumbra_ipc /}"

# The Git layer is pure data and protocol code (ADR-0082): objects, packfiles, pkt-line and the
# Smart HTTP bodies, reached through the `GitRemote` trait. No async runtime, sockets, TLS or
# HTTP stack, and no penumbra_* crate at all. Credentials live behind the capability, not here.
GIT_FORBIDDEN="$PURE_FORBIDDEN $UPPER_LAYERS penumbra_capability penumbra_core hyper rustls quinn"
GIT_FORBIDDEN="${GIT_FORBIDDEN/penumbra_git /}"

# The system ABI is the fixed boundary every backend implements: no_std + alloc and no
# dependencies at all, so a microkernel backend can implement it without std (ADR-0055).
SYS_ABI_FORBIDDEN="$PURE_FORBIDDEN $UPPER_LAYERS penumbra_capability penumbra_core capnp quinn rustls hyper"

# crate|space-separated forbidden packages
RULES=(
  "penumbra_capability|$PURE_FORBIDDEN $UPPER_LAYERS penumbra_core"
  "penumbra_core|$PURE_FORBIDDEN $UPPER_LAYERS"
  "penumbra_store|$RUNTIME_FORBIDDEN wasmtime penumbra_demo penumbra_vfs penumbra_sandbox penumbra_guest_abi penumbra_microvm penumbra_vmm_firecracker penumbra_vmm_vfkit penumbra_guest_agent penumbra_wasm penumbra_mcp"
  "penumbra_demo|$RUNTIME_FORBIDDEN wasmtime penumbra_vfs penumbra_sandbox penumbra_guest_abi penumbra_microvm penumbra_vmm_firecracker penumbra_vmm_vfkit penumbra_guest_agent penumbra_wasm penumbra_mcp"
  "penumbra_vfs|$RUNTIME_FORBIDDEN wasmtime penumbra_demo penumbra_sandbox penumbra_guest_abi penumbra_microvm penumbra_vmm_firecracker penumbra_vmm_vfkit penumbra_guest_agent penumbra_wasm penumbra_mcp"
  "penumbra_wasm|$RUNTIME_FORBIDDEN penumbra_demo penumbra_vfs penumbra_mcp"
  "penumbra_mcp|$RUNTIME_FORBIDDEN wasmtime penumbra_demo penumbra_vfs penumbra_sandbox penumbra_guest_abi penumbra_microvm penumbra_vmm_firecracker penumbra_vmm_vfkit penumbra_guest_agent penumbra_wasm"
  "penumbra_guest_abi|$RUNTIME_FORBIDDEN wasmtime penumbra_demo penumbra_vfs penumbra_sandbox penumbra_microvm penumbra_vmm_firecracker penumbra_vmm_vfkit penumbra_guest_agent penumbra_wasm penumbra_mcp"
  "penumbra_microvm|$RUNTIME_FORBIDDEN wasmtime penumbra_demo penumbra_vfs penumbra_vmm_firecracker penumbra_vmm_vfkit penumbra_wasm penumbra_mcp"
  "penumbra_vmm_firecracker|$RUNTIME_FORBIDDEN wasmtime penumbra_demo penumbra_vfs penumbra_wasm penumbra_mcp"
  "penumbra_vmm_vfkit|$RUNTIME_FORBIDDEN wasmtime penumbra_demo penumbra_vfs penumbra_wasm penumbra_mcp"
  "penumbra_guest_agent|$PURE_FORBIDDEN $UPPER_LAYERS_NO_AGENT penumbra_capability penumbra_core penumbra_store hyper rustls"
  "penumbra_sandbox|$PURE_FORBIDDEN hyper rustls $UPPER_LAYERS_NO_SANDBOX"
  "penumbra_scene|$SCENE_FORBIDDEN"
  "penumbra_compositor|$UI_FORBIDDEN winit penumbra_demo penumbra_shell"
  "penumbra_shell|$SHELL_FORBIDDEN"
  "penumbra_net|$NET_FORBIDDEN"
  "penumbra_console|$CONSOLE_FORBIDDEN"
  "penumbra_lockdown|$LOCKDOWN_FORBIDDEN"
  "penumbra_hal|$HAL_FORBIDDEN"
  "penumbra_sync|$SYNC_FORBIDDEN"
  "penumbra_transport|$TRANSPORT_FORBIDDEN"
  "penumbra_hal_net|$HAL_NET_FORBIDDEN"
  "penumbra_ipc|$IPC_FORBIDDEN capnpc"
  "penumbra_sys_abi|$SYS_ABI_FORBIDDEN"
  "penumbra_git|$GIT_FORBIDDEN"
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

# The system ABI has no dependencies at all (ADR-0055).
abi_deps=$(cargo tree -p penumbra_sys_abi -e normal --prefix none --format '{p}' | awk '{print $1}' | sort -u | grep -vx penumbra_sys_abi || true)
if [ -n "$abi_deps" ]; then
  echo "::error::penumbra_sys_abi must not have dependencies (ADR-0055); found:"
  echo "$abi_deps"
  status=1
fi

# ── Platform boundary (ADR-0047) ──────────────────────────────────────────────
# Only the platform crates may depend directly on OS binding crates. Everything
# else reaches the operating system through them (and, later, penumbra_sys_abi),
# so that replacing the kernel in Milestone 5 swaps backends instead of callers.
OS_BINDINGS="libc rustix nix winapi windows-sys windows security-framework security-framework-sys"
PLATFORM_CRATES="penumbra_hal penumbra_hal_net penumbra_lockdown penumbra_vmm_firecracker penumbra_vmm_vfkit penumbra_guest_agent"
members=$(sed -n '/^members = \[/,/^\]/p' Cargo.toml | grep -o '"[^"]*"' | tr -d '"' | xargs -n1 basename)
checked=0
for crate in $members; do
  case " $PLATFORM_CRATES " in *" $crate "*) continue ;; esac
  checked=$((checked + 1))
  direct=$(cargo tree -p "$crate" -e normal --depth 1 --target all --prefix none --format '{p}' | awk 'NR > 1 {print $1}' | sort -u)
  for bad in $OS_BINDINGS; do
    if grep -qx "$bad" <<<"$direct"; then
      echo "::error::$crate depends directly on the OS binding crate '$bad'; only $PLATFORM_CRATES may (ADR-0047)."
      status=1
    fi
  done
done

# ── Injected time and randomness (ADR-0048) ───────────────────────────────────
# Outside the platform crates, the wall clock and OS randomness come only from the
# injected Environment (penumbra_capability::env). Comments and tests are not checked.
AMBIENT_ENV='SystemTime::now|Uuid::new_v4|getrandom::'
for path in $(sed -n '/^members = \[/,/^\]/p' Cargo.toml | grep -o '"[^"]*"' | tr -d '"'); do
  crate=$(basename "$path")
  case " $PLATFORM_CRATES " in *" $crate "*) continue ;; esac
  hits=$(grep -rnE "$AMBIENT_ENV" "$path/src" 2>/dev/null | grep -vE '^[^:]+:[0-9]+:[[:space:]]*//' || true)
  if [ -n "$hits" ]; then
    echo "::error::$crate reads the OS clock or randomness directly; use the injected Environment (ADR-0048):"
    echo "$hits"
    status=1
  fi
done

# ── Storage through a granted capability (ADR-0049) ───────────────────────────
# ホストのファイルシステムは、許可されたストレージ（penumbra_capability::storage::TreeStorage）を
# 通じてだけ使う。プラットフォームのクレート以外の src/ では std::fs を拒否する（コメント行は除く）。
AMBIENT_FS='std::fs|std::[{][^}]*[^_[:alnum:]]fs[^_[:alnum:]]'
for path in $(sed -n '/^members = \[/,/^\]/p' Cargo.toml | grep -o '"[^"]*"' | tr -d '"'); do
  crate=$(basename "$path")
  case " $PLATFORM_CRATES " in *" $crate "*) continue ;; esac
  hits=$(grep -rnE "$AMBIENT_FS" "$path/src" 2>/dev/null | grep -vE '^[^:]+:[0-9]+:[[:space:]]*//' || true)
  if [ -n "$hits" ]; then
    echo "::error::$crate uses the host filesystem directly; take a TreeStorage capability instead (ADR-0049):"
    echo "$hits"
    status=1
  fi
done

# ── Network through a granted transport (ADR-0050) ────────────────────────────
# Host sockets are opened only by the platform crates. Everything else takes a
# penumbra_transport network (StreamNetwork / DatagramNetwork) at startup.
AMBIENT_NET='tokio::net|std::net::(TcpListener|TcpStream|UdpSocket)|std::net::[{][^}]*(TcpListener|TcpStream|UdpSocket)|Endpoint::(client|server)[(]'
for path in $(sed -n '/^members = \[/,/^\]/p' Cargo.toml | grep -o '"[^"]*"' | tr -d '"'); do
  crate=$(basename "$path")
  case " $PLATFORM_CRATES " in *" $crate "*) continue ;; esac
  hits=$(grep -rnE "$AMBIENT_NET" "$path/src" 2>/dev/null | grep -vE '^[^:]+:[0-9]+:[[:space:]]*//' || true)
  if [ -n "$hits" ]; then
    echo "::error::$crate opens host sockets directly; take a penumbra_transport network instead (ADR-0050):"
    echo "$hits"
    status=1
  fi
done

if [ "$status" -eq 0 ]; then
  echo "Crate layering OK: ${#RULES[@]} crates checked (pure core, runtime and UI layers)."
  echo "Platform boundary OK: $checked crates have no direct OS bindings (ADR-0047)."
  echo "Injected environment OK: no direct OS clock or randomness outside $PLATFORM_CRATES (ADR-0048)."
  echo "Storage boundary OK: no direct host filesystem access outside $PLATFORM_CRATES (ADR-0049)."
  echo "Transport boundary OK: no direct host sockets outside $PLATFORM_CRATES (ADR-0050)."
fi
exit "$status"
