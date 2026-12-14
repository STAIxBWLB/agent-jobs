#!/usr/bin/env bash
# Local policy checks. Only the local binary runs. Other target names and
# signing decisions are fixtures, never release artifacts.
set -euo pipefail
cd "$(dirname "$0")/.."
binary=${1:?path to a native ajob required}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/bin" "$work/dist" "$work/proof" "$work/draft" "$work/unpacked"
tag=$(scripts/check-versions.sh)
reject() {
  if "$@" > "$work/log" 2>&1; then
    echo "Expected rejection from $1" >&2
    exit 1
  fi
}

# The recorded head SHA must be the ref checked out by CI.
grep -Fxq "          ref: \${{ github.event.pull_request.head.sha || github.sha }}" .github/workflows/ci.yml ||
  { echo "ci.yml must check out the recorded head SHA" >&2; exit 1; }

# No real tags, CI queries, signing material or release API calls.
cat > "$work/bin/gh" <<'STUB'
#!/bin/sh
case "$*" in
  */actions/workflows/ci.yml/runs*)
    case "$CI_CASE" in
      direct) echo "pull_request $(git rev-parse HEAD)" ;;
      success|other) echo "workflow_dispatch 0000000000000000000000000000000000000001" ;;
      unrelated) echo "pull_request_target $(git rev-parse HEAD)" ;;
      none) exit 0 ;;
      *) exit 1 ;;
    esac ;;
  */git/commits/*)
    if [ "$CI_CASE" = success ]; then git rev-parse 'HEAD^{tree}'; else echo different; fi ;;
  */commits/v*) git rev-parse HEAD ;;
  *) exit 1 ;;
esac
STUB
chmod +x "$work/bin/gh"
ci() {
  PATH="$work/bin:$PATH" GITHUB_REPOSITORY=fixture/repo CI_CASE="$1" scripts/check-ci.sh "$2"
}
ci direct "$tag"
ci success "$tag"
reject ci unrelated "$tag"
reject ci success v999.999.999
reject ci success "$tag-rc;exit"
reject ci none "$tag"
reject ci other "$tag"
test "$(env -i PATH="$PATH" scripts/sign-macos-release.sh "$binary")" = signed=false

dist=$work/dist
proof=$work/proof
targets=(aarch64-apple-darwin x86_64-apple-darwin x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu)
for target in "${targets[@]}"; do
  dir="$work/$target"
  scripts/package-release.sh "$tag" "$target" "$binary" "$dir"
  sum=$(scripts/verify-release.py "$tag" "$dir" --target "$target")
  cp "$dir"/* "$dist/"
  printf '%s signed=true\n' "$sum" > "$proof/$target"
done
tar -xzf "$dist/ajob-$tag-${targets[0]}.tar.gz" -C "$work/unpacked"
scripts/smoke.sh "$work/unpacked/ajob" "${tag#v}"
verify() { scripts/verify-release.py "$tag" "$dist" --evidence "$proof"; }
verify | grep -qx publish=true
for target in "${targets[@]:0:2}"; do
  mv "$proof/$target" "$work/signed"
  reject verify
  sed 's/signed=true/signed=false/' "$work/signed" > "$proof/$target"
  verify | grep -qx publish=false
  mv "$work/signed" "$proof/$target"
done

stem=ajob-$tag-${targets[0]}
archive=$dist/$stem.tar.gz
cp "$dist"/* "$work/draft/"
draft() { scripts/verify-release.py "$tag" "$dist" --draft "$work/draft"; }
draft
mv "$work/draft/$stem.tar.gz" "$work/draft/extra.tar.gz"
reject draft
mv "$work/draft/extra.tar.gz" "$work/draft/$stem.tar.gz"
mv "$archive" "$work/missing"
reject verify
mv "$work/missing" "$archive"
cp "$archive" "$dist/extra.tar.gz"
reject verify
rm "$dist/extra.tar.gz"
printf x >> "$archive"
reject verify
cp "$work/draft/$stem.tar.gz" "$archive"
printf x >> "$work/draft/$stem.tar.gz"
reject draft

# Even a valid checksum cannot substitute for the required archive contents.
python3 - "$archive" "$dist/$stem.sha256" <<'PY'
import hashlib
from pathlib import Path
import sys
import tarfile

archive, check = map(Path, sys.argv[1:])
with tarfile.open(archive, "w:gz") as tar:
    tar.add(archive.parent.parent / "unpacked" / "ajob", arcname="ajob")
check.write_text(f"{hashlib.sha256(archive.read_bytes()).hexdigest()}  {archive.name}\n")
PY
reject verify
grep -q 'Unexpected members' "$work/log"
cp "$work/${targets[0]}"/* "$dist/"

# A substituted archive cannot pass by supplying a corresponding checksum.
python3 - "$archive" "$dist/$stem.sha256" <<'PY'
import gzip
import hashlib
from pathlib import Path
import sys

archive, check = map(Path, sys.argv[1:])
changed = gzip.compress(gzip.decompress(archive.read_bytes()), compresslevel=1, mtime=1)
archive.write_bytes(changed)
check.write_text(f"{hashlib.sha256(changed).hexdigest()}  {archive.name}\n")
PY
reject verify
grep -q 'Invalid smoke evidence' "$work/log"
cp "$work/${targets[0]}"/* "$dist/"
for target in "${targets[@]}"; do
  for ext in tar.gz sha256; do
    name=ajob-$tag-$target.$ext
    rc=ajob-$tag-rc.1-$target.$ext
    mv "$dist/$name" "$dist/$rc"
  done
  sed "s/ajob-$tag-/ajob-$tag-rc.1-/" "$dist/$rc" > "$work/checksum"
  mv "$work/checksum" "$dist/$rc"
  printf '%s signed=true\n' "$(cut -d' ' -f1 "$dist/$rc")" > "$proof/$target"
done
scripts/verify-release.py "$tag-rc.1" "$dist" --evidence "$proof" | grep -qx publish=false
echo "Release policy checks passed"
