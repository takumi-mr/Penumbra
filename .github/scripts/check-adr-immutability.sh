#!/usr/bin/env bash
# Enforces ADR immutability (see docs/adr/0020-run-adr-guard-from-base-via-pull-request-target.md).
#
# For every docs/adr/NNNN-*.md file that is "Accepted" at the merge base, the only
# permitted change is the Status line moving to "Deprecated" or
# "Superseded by ADR-XXXX" (where ADR-XXXX exists at HEAD).
# Deleting or renaming an accepted ADR is never permitted.
# With ADR_AMEND=true (the `adr-amend` PR label), in-place edits to accepted ADRs
# are allowed but reported; deletion and renaming are still rejected.
#
# Usage: check-adr-immutability.sh <base-ref> [head-ref]
set -euo pipefail

base_ref="${1:?usage: check-adr-immutability.sh <base-ref> [head-ref]}"
head_ref="${2:-HEAD}"
allow_amend="${ADR_AMEND:-false}"

merge_base="$(git merge-base "$base_ref" "$head_ref")"
status_re='^- \*\*Status:\*\*'

status_of() { # <rev> <path>
  git show "$1:$2" 2>/dev/null | grep -m1 -E "$status_re" | sed -E 's/^- \*\*Status:\*\*[[:space:]]*//' || true
}

body_without_status() { # <rev> <path>
  git show "$1:$2" | grep -v -E "$status_re"
}

adr_exists_at_head() { # <NNNN>
  git ls-tree --name-only "$head_ref" docs/adr/ | grep -q -E "^docs/adr/$1-.*\.md$"
}

failures=0
fail() { echo "::error file=$1::$2"; failures=$((failures + 1)); }

while IFS=$'\t' read -r change path new_path; do
  case "$path" in
    docs/adr/[0-9][0-9][0-9][0-9]-*.md) ;;
    *) continue ;;
  esac
  [[ "$change" == A ]] && continue

  base_status="$(status_of "$merge_base" "$path")"
  [[ "$base_status" == Accepted* ]] || continue

  case "$change" in
    D)
      fail "$path" "Accepted ADR must not be deleted. Supersede it with a new ADR instead."
      continue
      ;;
    R*)
      fail "$path" "Accepted ADR must not be renamed (to ${new_path})."
      continue
      ;;
  esac

  head_status="$(status_of "$head_ref" "$path")"
  if diff -q <(body_without_status "$merge_base" "$path") <(body_without_status "$head_ref" "$path") >/dev/null; then
    if [[ "$head_status" == "$base_status" ]]; then
      continue
    fi
    if [[ "$head_status" == Deprecated* ]]; then
      echo "ok: $path Accepted -> Deprecated"
      continue
    fi
    if [[ "$head_status" =~ ^Superseded\ by\ \[?ADR-([0-9]{4}) ]]; then
      successor="${BASH_REMATCH[1]}"
      if adr_exists_at_head "$successor"; then
        echo "ok: $path Accepted -> Superseded by ADR-$successor"
        continue
      fi
      fail "$path" "Superseding ADR-$successor does not exist under docs/adr/."
      continue
    fi
    fail "$path" "Accepted ADR status may only change to 'Deprecated' or 'Superseded by ADR-XXXX' (got: '$head_status')."
    continue
  fi

  if [[ "$allow_amend" == true ]]; then
    echo "::warning file=$path::Accepted ADR edited in place under the 'adr-amend' label. Limit this to typo/link fixes."
    continue
  fi
  fail "$path" "Accepted ADR content must not be edited. Write a new ADR that supersedes it, or add the 'adr-amend' label for typo/link fixes."
done < <(git diff --name-status -M "$merge_base" "$head_ref" -- docs/adr)

if (( failures > 0 )); then
  echo "ADR immutability check failed with $failures violation(s)."
  exit 1
fi
echo "ADR immutability check passed."
