#!/usr/bin/env bash
# With no tag, print the workspace tag for a pull request build.
set -euo pipefail
cd "$(dirname "$0")/.."
version=$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' Cargo.toml)
tag=${1-v$version}
if [[ ! "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[A-Za-z0-9]+([.-][A-Za-z0-9]+)*)?$ ||
      "${tag%%-*}" != "v$version" ]]; then
  echo "Expected v$version with an optional prerelease suffix" >&2
  exit 1
fi
# A pushed tag never moves, so missing notes must fail the pull request build.
# A link could publish another file of the release runner.
if [[ -L release-notes || -L "release-notes/v$version.md" ]]; then
  echo "Expected release notes in release-notes/v$version.md, not a link" >&2
  exit 1
fi
if [[ ! -f "release-notes/v$version.md" || ! -s "release-notes/v$version.md" ]]; then
  echo "Expected release notes in release-notes/v$version.md" >&2
  exit 1
fi
# The panel and the binary ship as one version.
if ! grep -Fxq "    version: \"$version\"," console/plugin.ts; then
  echo "Console version mismatch. Update console/plugin.ts to $version." >&2
  exit 1
fi
printf '%s\n' "$tag"
