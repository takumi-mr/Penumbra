#!/usr/bin/env bash
# Verify that the pure core crates do not (transitively) depend on async
# runtimes, I/O-heavy runtimes or rendering stacks (ADR-0030).
# Usage: bash .github/scripts/check-core-purity.sh
set -euo pipefail

PURE_CRATES=(penumbra_capability penumbra_core)
FORBIDDEN=(tokio tokio-util rayon arc-swap wasmtime wgpu winit taffy tracing-subscriber)

status=0
for crate in "${PURE_CRATES[@]}"; do
  deps=$(cargo tree -p "$crate" -e normal --prefix none --format '{p}' | awk '{print $1}' | sort -u)
  for bad in "${FORBIDDEN[@]}"; do
    if grep -qx "$bad" <<<"$deps"; then
      echo "::error::$crate must not depend on '$bad' (ADR-0030). Path:"
      cargo tree -p "$crate" -e normal -i "$bad" || true
      status=1
    fi
  done
done

if [ "$status" -eq 0 ]; then
  echo "Core purity OK: ${PURE_CRATES[*]} are free of ${FORBIDDEN[*]}."
fi
exit "$status"
