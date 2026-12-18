#!/bin/sh
set -eu
export CARGO_BUILD_JOBS=2
"$(dirname "$0")/check-agents.sh"
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace -- --test-threads=2
