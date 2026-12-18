#!/bin/sh
# Size guard for the root AGENTS.md (#19). An agent session loads it after a
# personal instruction file, each under a path header, so the root and the
# combined input both have a budget. The personal files here are synthetic:
# no real home directory is read.
set -eu
CDPATH='' cd -- "$(dirname -- "$0")/.."

root_budget=12000  # the complete root, generated blocks included
input_budget=32768 # personal file, both headers and the root together
personal=12288

size() { wc -c < "$1" | tr -d ' '; }

# fits ROOT PERSONAL: the root fits its budget and the combined input fits its own
fits() {
  {
    printf '<!-- From: /personal/AGENTS.md -->\n' && cat "$2" &&
      printf '\n\n<!-- From: /project/AGENTS.md -->\n' && cat "$1"
  } > "$tmp/input" || {
    echo "cannot read $1 or $2" >&2
    exit 2
  }
  [ "$(size "$1")" -le "$root_budget" ] && [ "$(size "$tmp/input")" -le "$input_budget" ]
}

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fill() { head -c "$1" /dev/zero | tr '\0' x > "$2"; }
fill "$personal" "$tmp/personal"
fill "$((root_budget + 1))" "$tmp/oversized-root"
fill "$input_budget" "$tmp/oversized-personal"

if ! fits AGENTS.md "$tmp/personal"; then
  echo "AGENTS.md is $(size AGENTS.md) B: over $root_budget B, or over $input_budget B with a $personal B personal file" >&2
  exit 1
fi
# Negative controls: one byte over the root budget, and an input over its budget.
if fits "$tmp/oversized-root" "$tmp/personal" || fits AGENTS.md "$tmp/oversized-personal"; then
  echo "the AGENTS.md size guard accepted an oversized case" >&2
  exit 1
fi
echo "AGENTS.md is $(size AGENTS.md) B of $root_budget B and fits $input_budget B with a $personal B personal file"
