#!/bin/sh
# This script also runs without network or Python inside the glibc 2.17 image.
set -eu
binary=${1:?absolute binary path required}
version=${2:?expected workspace version required}
case "$binary" in /*) ;; *) exit 2 ;; esac
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/.ajob" "$work/home" "$work/bin"
run() {
  env -i HOME="$work/home" PATH="$work/bin" "$binary" --workspace "$work" "$@"
}
[ "$(run --version)" = "ajob $version" ]
run --help | grep 'install' > /dev/null
env -i "$binary" manifest --json > "$work/manifest"
grep -Fq "\"version\": \"$version\"" "$work/manifest"
grep -q '"name": "ajob_status"' "$work/manifest"
printf '%s\n' '{"units":[]}' > "$work/.ajob/scheduler.json"
cat > "$work/.ajob/jobs.toml" <<'TOML'
schema = 2
[[jobs]]
id = "smoke"
title = "Archive smoke test"
program = { command = "/bin/sh", args = ["-c", "echo ran >> result"] }
schedule = { hour = 1, minute = 2 }
logs = { dir = "logs" }
TOML
apply() {
  run --json "$1" > "$work/plan"
  fingerprint=$(sed -n 's/.*"fingerprint": "\([a-f0-9]*\)".*/\1/p' "$work/plan")
  [ "${#fingerprint}" -eq 64 ]
  run --json "$1" --confirm "$fingerprint" > "$work/applied"
  grep -q '"applied": true' "$work/applied"
}
apply install
[ ! -e "$work/result" ]
run --json run smoke > "$work/receipt"
grep -q '"exitCode": 0' "$work/receipt"
[ "$(cat "$work/result")" = ran ]
run status > "$work/status"
grep -q 'ajob Status' "$work/status"
run --json status > "$work/status"
grep -q '"confirmed": {' "$work/status"
run jobs > "$work/jobs"
grep -q '"verification": "unknown"' "$work/jobs"
grep -q '"failure": null' "$work/jobs"
printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"smoke","version":"1"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"ajob_receipts","arguments":{"id":"smoke"}}}' |
  run mcp > "$work/replies"
[ "$(wc -l < "$work/replies")" -eq 2 ]
grep -q '"isError":false' "$work/replies"
apply rollback
grep -Fq '"units": []' "$work/.ajob/scheduler.json"
echo "Simulated install, run and rollback passed for ajob $version"
