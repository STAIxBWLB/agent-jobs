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

# Missing release notes must fail before a tag exists.
mkdir -p "$work/bare/scripts" "$work/bare/console"
cp Cargo.toml "$work/bare/"
cp console/plugin.ts "$work/bare/console/"
cp scripts/check-versions.sh "$work/bare/scripts/"
reject "$work/bare/scripts/check-versions.sh"
grep -q "release-notes/$tag.md" "$work/log"
mkdir -p "$work/bare/release-notes/$tag.md/not-a-file"
reject "$work/bare/scripts/check-versions.sh"
grep -q "release-notes/$tag.md" "$work/log"
# So must notes that are a link, or that lie behind one.
rm -r "$work/bare/release-notes"
mkdir "$work/bare/release-notes" "$work/notes"
echo Notes | tee "$work/notes/$tag.md" > "$work/bare/release-notes/$tag.md"
test "$("$work/bare/scripts/check-versions.sh")" = "$tag"
# The console plugin has the version of the binary.
sed 's/^    version: ".*",$/    version: "0.0.0",/' console/plugin.ts > "$work/bare/console/plugin.ts"
reject "$work/bare/scripts/check-versions.sh"
grep -q 'Console version mismatch' "$work/log"
rm "$work/bare/console/plugin.ts"
reject "$work/bare/scripts/check-versions.sh"
grep -q 'Console version mismatch' "$work/log"
cp console/plugin.ts "$work/bare/console/"
ln -sf "$work/notes/$tag.md" "$work/bare/release-notes/$tag.md"
reject "$work/bare/scripts/check-versions.sh"
grep -q 'not a link' "$work/log"
rm -r "$work/bare/release-notes"
ln -s "$work/notes" "$work/bare/release-notes"
reject "$work/bare/scripts/check-versions.sh"
grep -q 'not a link' "$work/log"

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

# Exercise just the submission block without signing or touching a keychain.
sed -n '/^result=".*notary-result.json"/,/^fi$/p' scripts/sign-macos-release.sh > "$work/submit"
cat > "$work/bin/xcrun" <<'STUB'
#!/bin/sh
echo "private diagnostics" >&2
if [ "$CASE" = failed ]; then exit 1; fi
echo '{"id":"00000000-0000-0000-0000-000000000001","status":"Invalid","message":"private diagnostics"}'
STUB
chmod +x "$work/bin/xcrun"
ln -s "$(command -v jq)" "$work/bin/jq"
for scenario in rejected failed; do
  reject env -i PATH="$work/bin" work="$work" CASE="$scenario" "$BASH" -e "$work/submit"
  if grep -q private "$work/log"; then exit 1; fi
  grep -q 'xcrun notarytool log' "$work/log"
  if [[ "$scenario" == rejected ]]; then
    grep -q 'Invalid.*log 00000000-0000-0000-0000-000000000001' "$work/log"
  else
    grep -q unavailable "$work/log"
  fi
done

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

# Run the workflow's draft step against local assets and a fake release API.
awk '/^        id: draft$/ {step=1} step && /^        run: \|$/ {run=1; next}
     run && /^      - / {exit}
     run && /^          / {print substr($0,11)}' .github/workflows/release.yml > "$work/release"
cat > "$work/bin/gh" <<'STUB'
#!/bin/sh
set -eu
case "$*" in
  "api graphql "*)
    case "$CASE" in
      fresh) echo absent ;;
      published) echo published ;;
      *) echo 42 ;;
    esac ;;
  api\ */commits/*)
    if [ -f moved ]; then echo changed; else git rev-parse HEAD; fi ;;
  "release view "*) echo 42 ;;
  "release create "*" --draft "*) echo create >> writes ;;
  "api --silent -X PATCH repos/fixture/repo/releases/42 -f tag_name=$GITHUB_REF_NAME -F body=@notes.md") echo refresh >> writes ;;
  "release upload "*" --clobber")
    echo upload >> writes
    cp tested/dist/* assets/
    if [ "$CASE" = moved_draft ]; then touch moved; fi ;;
  "release download "*) cp -R assets draft ;;
  "api --silent -X PATCH repos/fixture/repo/releases/42 -f tag_name=$GITHUB_REF_NAME -F draft=false")
    echo publish >> writes
    if [ "$CASE" = moved_public ]; then touch moved; fi
    if [ "$CASE" = lost_response ]; then touch moved; exit 1; fi ;;
  "api --silent -X PATCH repos/fixture/repo/releases/42 -f tag_name=$GITHUB_REF_NAME -F draft=true") echo redraft >> writes ;;
  *) exit 1 ;;
esac
STUB
mkdir -p "$work/job/tested"
ln -s "$dist" "$work/job/tested/dist"
ln -s "$PWD/scripts" "$work/job/scripts"
cp -R release-notes "$work/job/release-notes"
for tool in bash cp dirname git grep python3 sed touch; do
  ln -s "$(command -v "$tool")" "$work/bin/$tool"
done
git_dir=$(git rev-parse --absolute-git-dir)
release() (
  cd "$work/job" || exit 1
  rm -rf draft moved assets
  mkdir assets
  : > writes
  if [[ "$1" != fresh ]]; then echo partial > "assets/$stem.tar.gz"; fi
  env -i PATH="$work/bin" GIT_DIR="$git_dir" GITHUB_REPOSITORY=fixture/repo \
    GITHUB_REF_NAME="$tag" CASE="$1" SIGNED=true PUBLISH=true bash ../release
)
release fresh
grep -qx create "$work/job/writes"
generated=$'\n\nLinux requires glibc 2.17 or later.'
cmp <(cat "release-notes/$tag.md"; echo "$generated") "$work/job/notes.md"
echo stale > "$work/job/notes.md"
release retry
cmp <(cat "release-notes/$tag.md"; echo "$generated") "$work/job/notes.md"
test "$(cat "$work/job/writes")" = $'refresh\nupload\npublish'
# The generated lines start a paragraph, also after notes without a final newline.
for notes in 'Last note.' $'Last note.\n'; do
  printf %s "$notes" > "$work/job/release-notes/$tag.md"
  release retry
  test "$(sed -n '1p;2p;$p' "$work/job/notes.md")" = $'Last note.\n\nLinux requires glibc 2.17 or later.'
done
reject release published
test ! -s "$work/job/writes"
reject release moved_draft
test "$(cat "$work/job/writes")" = $'refresh\nupload'
for scenario in moved_public lost_response; do
  reject release "$scenario"
  test "$(cat "$work/job/writes")" = $'refresh\nupload\npublish\nredraft'
done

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

# Nor can one whose console plugin differs from the source.
python3 - "$archive" "$dist/$stem.sha256" <<'PY'
import hashlib
import io
from pathlib import Path
import sys
import tarfile

archive, check = map(Path, sys.argv[1:])
with tarfile.open(archive, "r:gz") as tar:
    files = [(m, tar.extractfile(m).read()) for m in tar.getmembers()]
with tarfile.open(archive, "w:gz") as tar:
    for member, data in files:
        if member.name == "console/plugin.ts":
            data += b"\n"
            member.size = len(data)
        tar.addfile(member, io.BytesIO(data))
check.write_text(f"{hashlib.sha256(archive.read_bytes()).hexdigest()}  {archive.name}\n")
PY
reject verify
grep -q 'Altered console plugin' "$work/log"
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
