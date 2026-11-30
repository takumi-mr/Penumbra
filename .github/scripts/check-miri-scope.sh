#!/usr/bin/env bash
# Verify that the crate excluded from the Miri run (ADR-0038) cannot hide a test.
#
# `cargo miri test --workspace --exclude penumbrad` skips the binary crate because it
# links every other crate (cargo-miri fails on its command line length on Windows).
# That is only safe while every test in it is ignored under Miri, so this check fails
# when a test in bins/penumbrad/tests lacks `#[cfg_attr(miri, ignore = "...")]`.
# Usage: bash .github/scripts/check-miri-scope.sh
set -euo pipefail

DIR="bins/penumbrad/tests"
tests=0
ignored=0
while IFS= read -r -d '' f; do
  t=$(grep -cE '^\s*#\[(tokio::)?test\b' "$f" || true)
  # Join lines so that a multi-line `#[cfg_attr(\n miri,\n ignore = ...)]` is counted too.
  # `grep` exits 1 when a file has no match (for example main.rs), so tolerate that.
  i=$({ tr -d '\n\r' <"$f" | grep -oE 'cfg_attr\( *miri *, *ignore' || true; } | wc -l | tr -d ' ')
  tests=$((tests + t))
  ignored=$((ignored + i))
done < <(find "$DIR" -name '*.rs' -print0)

if [ "$tests" -ne "$ignored" ]; then
  echo "::error::$DIR has $tests tests but only $ignored are ignored under Miri (ADR-0038)."
  echo "Add #[cfg_attr(miri, ignore = \"...\")] to each test, or move the test into a crate that Miri runs."
  exit 1
fi
echo "Miri scope OK: all $tests tests in $DIR are ignored under Miri."
