#!/usr/bin/env bash
# Sign the macOS ajob with the Developer ID (hardened runtime, timestamp), notarize it and
# verify the signature. It is the only binary in the archive.
#   scripts/sign-macos-release.sh <path to ajob>
#     All Apple values set: sign, notarize, verify; prints signed=true.
#     None set: keep the linker's ad-hoc signature; prints signed=false.
#     Only some set: fail.
#     Signs on a GitHub Actions runner only: it replaces the user's keychain search list.
#   scripts/sign-macos-release.sh --verify-archive <archive>
#     Check the ajob in a release archive: Developer ID of APPLE_TEAM_ID and a notarization ticket.
set -euo pipefail

names=(APPLE_TEAM_ID APPLE_CERTIFICATE APPLE_CERTIFICATE_PASSWORD KEYCHAIN_PASSWORD
  APPLE_API_KEY APPLE_API_KEY_ID APPLE_API_ISSUER_ID)

output() {
  echo "$1"
  if [[ -n "${GITHUB_OUTPUT:-}" ]]; then echo "$1" >>"$GITHUB_OUTPUT"; fi
}

verify_binary() {
  local binary="$1" details
  [[ "${APPLE_TEAM_ID:-}" =~ ^[A-Z0-9]{10}$ ]] || { echo "Invalid APPLE_TEAM_ID" >&2; exit 1; }
  codesign --verify --strict \
    -R "=anchor apple generic and certificate leaf[subject.OU] = \"$APPLE_TEAM_ID\"" "$binary"
  details="$(codesign -dv --verbose=4 "$binary" 2>&1)"
  grep -E '^Authority=Developer ID Application:' <<<"$details" >/dev/null
  grep -E '^CodeDirectory .*flags=.*[(]runtime[)]' <<<"$details" >/dev/null
  grep -E '^Timestamp=.' <<<"$details" >/dev/null
  if grep -Ei '^Timestamp=(none|not set)' <<<"$details" >/dev/null; then
    echo "The signature lacks a secure timestamp" >&2
    exit 1
  fi
}

if [[ "${1:-}" == --verify-archive ]]; then
  archive="${2:?archive is required}"
  work="$(mktemp -d)"
  trap 'rm -rf "$work"' EXIT
  tar -xOzf "$archive" ajob >"$work/ajob"
  chmod 755 "$work/ajob"
  verify_binary "$work/ajob"
  # A standalone executable has no stapled ticket, and spctl's install assessment is for
  # installer packages: ask codesign to check the notarization ticket online instead.
  requirement="=notarized and anchor apple generic and certificate leaf[subject.OU] = \"$APPLE_TEAM_ID\""
  result=
  for attempt in 1 2 3; do
    if result="$(codesign --verify --strict --check-notarization -R "$requirement" \
      "$work/ajob" 2>&1)"; then
      exit 0
    fi
    if [[ "$attempt" != 3 ]]; then sleep 10; fi
  done
  printf '%s\n' "$result" >&2
  exit 1
fi

binary="${1:?path to ajob is required}"
set_count=0
for var in "${names[@]}"; do
  if [[ -n "${!var:-}" ]]; then set_count=$((set_count + 1)); fi
done
if (( set_count == 0 )); then
  echo "No Apple signing values: keeping the ad-hoc signature" >&2
  output signed=false
  exit 0
fi
if (( set_count != ${#names[@]} )); then
  for var in "${names[@]}"; do
    [[ -n "${!var:-}" ]] || echo "$var is missing; set all Apple signing values or none" >&2
  done
  exit 1
fi
[[ "$APPLE_TEAM_ID" =~ ^[A-Z0-9]{10}$ ]] || { echo "Invalid APPLE_TEAM_ID" >&2; exit 1; }
[[ "${GITHUB_ACTIONS:-}" == true ]] ||
  { echo "Signing replaces the keychain search list: run it in the release workflow" >&2; exit 1; }

umask 077
work="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/ajob-signing.XXXXXX")"
keychain="$work/signing.keychain-db"
cleanup() {
  security delete-keychain "$keychain" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT
printf '%s' "$APPLE_CERTIFICATE" | base64 --decode >"$work/identity.p12"
security create-keychain -p "$KEYCHAIN_PASSWORD" "$keychain"
security list-keychains -d user -s "$keychain"
security unlock-keychain -p "$KEYCHAIN_PASSWORD" "$keychain"
security set-keychain-settings -t 21600 -u "$keychain"
security import "$work/identity.p12" -f pkcs12 -k "$keychain" \
  -P "$APPLE_CERTIFICATE_PASSWORD" -T /usr/bin/codesign >/dev/null
security set-key-partition-list -S apple-tool:,apple:,codesign: -s \
  -k "$KEYCHAIN_PASSWORD" "$keychain" >/dev/null
identity="$(security find-identity -v -p codesigning "$keychain" |
  awk '/"Developer ID Application:/ {print $2}')"
[[ "$identity" =~ ^[[:xdigit:]]{40}$ ]] ||
  { echo "Expected exactly one Developer ID Application identity" >&2; exit 1; }

codesign --force --options runtime --timestamp --sign "$identity" "$binary"
verify_binary "$binary"

case "$APPLE_API_KEY" in
  '-----BEGIN PRIVATE KEY-----'*) printf '%s' "$APPLE_API_KEY" >"$work/notary-key.p8" ;;
  *) printf '%s' "$APPLE_API_KEY" | tr -d '[:space:]' | base64 --decode >"$work/notary-key.p8" ;;
esac
grep -Fx -- '-----BEGIN PRIVATE KEY-----' "$work/notary-key.p8" >/dev/null
ditto -c -k --keepParent "$binary" "$work/ajob.zip"
result="$work/notary-result.json"
if ! xcrun notarytool submit "$work/ajob.zip" \
    --key "$work/notary-key.p8" --key-id "$APPLE_API_KEY_ID" --issuer "$APPLE_API_ISSUER_ID" \
    --wait --output-format json >"$result" 2>/dev/null ||
    ! jq -e '.status == "Accepted"' "$result" >/dev/null 2>&1; then
  # Tool errors and free-form messages can contain signing arguments.
  submission=$(jq -r '.id' "$result" 2>/dev/null || true)
  status=$(jq -r '.status' "$result" 2>/dev/null || true)
  case "$status" in
    Accepted|Invalid|Rejected|"In Progress") ;;
    *) status=unavailable ;;
  esac
  if [[ "$submission" =~ ^[[:xdigit:]]{8}(-[[:xdigit:]]{4}){3}-[[:xdigit:]]{12}$ ]]; then
    echo "Notarization status: $status. Fetch the log with xcrun notarytool log $submission" >&2
  else
    echo "Notarization status: $status. Find the submission ID with xcrun notarytool history and use it with xcrun notarytool log." >&2
  fi
  exit 1
fi
output signed=true
