#!/usr/bin/env bash
set -euo pipefail
project="$(cd "$(dirname "$0")/.." && pwd)"
tag=$("$project/scripts/check-versions.sh" "${1:?tag required}")
target=${2:?target required}
binary=${3:?binary required}
out=${4:?output directory required}
case "$target" in
  aarch64-apple-darwin|x86_64-apple-darwin|aarch64-unknown-linux-gnu|x86_64-unknown-linux-gnu) ;;
  *) echo "Unsupported target" >&2; exit 1 ;;
esac
[[ -f "$binary" && -x "$binary" && ! -L "$binary" ]] ||
  { echo "Missing executable" >&2; exit 1; }
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$out"
out=$(cd "$out" && pwd)
export COPYFILE_DISABLE=1
unset TAR_OPTIONS
install -m 755 "$binary" "$work/ajob"
install -m 644 "$project/LICENSE" "$work/LICENSE"
mkdir "$work/console"
install -m 644 "$project/console/plugin.ts" "$work/console/plugin.ts"
"$project/scripts/notices.py" "$target" >> "$work/LICENSE"

stem=ajob-$tag-$target
cd "$out"
if tar --version | grep -q bsdtar; then
  flags=(--uid 0 --gid 0 --uname root --gname root --no-xattrs --no-mac-metadata)
else
  flags=(--owner=0 --group=0 --numeric-owner)
fi
tar "${flags[@]}" -czf "$stem.tar.gz" -C "$work" ajob LICENSE console/plugin.ts
if command -v sha256sum >/dev/null; then
  sha256sum "$stem.tar.gz" > "$stem.sha256"
else
  shasum -a 256 "$stem.tar.gz" > "$stem.sha256"
fi
