# Agent Jobs

This J1 draft exercises job declarations, admission and recovery on macOS with a simulated scheduler. It renders LaunchAgent property lists and stores registrations in a disposable workspace. It never calls launchctl. The runner executes the declared program locally, so use only trusted synthetic fixtures.

**Maru import is preview-only.** Every confirmation is refused while the effective enabled-state rule is pending. Preview selections are provisional. The additional receipt outcomes and interrupted-run replay policy are also pending. An unfinished run blocks admission for its job.

## Check the workspace

Run `scripts/check.sh` with Rust 1.93.0, rustfmt and Clippy. The integration tests create temporary workspaces, run synthetic commands and exercise the CLI across process boundaries.

## Try an explicit job

From the repository root, create a disposable workspace and preview one installation.

```sh
cargo build --locked -p ajob
demo=$(mktemp -d)
mkdir "$demo/.ajob"
echo '{"units":[]}' > "$demo/.ajob/scheduler.json"
cat > "$demo/.ajob/jobs.toml" <<'TOML'
schema = 2
[[jobs]]
id = "demo"
title = "Local example"
program = { command = "/usr/bin/true" }
schedule = { hour = 9, minute = 30, daysOfWeek = [1, 3, 5] }
logs = { dir = "logs" }
TOML
target/debug/ajob --workspace "$demo" install --id demo
```

- Review the selected IDs, exclusions, retired labels and replacement unit contents. Repeat the same command with `--confirm` followed by the returned fingerprint. It binds the action, caller marker, canonical workspace, selection, declarations, simulated inventory, evidence and proposed units. A changed input requires a new preview.
- `install` and `start` both register enabled explicit jobs in this simulation. An externally owned schedule requires `externalLabel` and, when applicable, `externalGuard` matching the observed registrations. The fixture builder in `crates/ajob/tests/workspace.rs` demonstrates the inventory format.
- Use the same executable and workspace with `run demo` for manual execution or `exec demo` for a scheduler invocation. The workspace guard invokes `tick` for missedFire jobs. Child output is discarded. Receipts in `.ajob/receipts.json` contain execution metadata. The success ledger in `.ajob/state.json` is separate from verification.
- `status` separates confirmed jobs, deferred IDs and drift. `doctor` exits unsuccessfully for drift or missing evidence. Synthetic health evidence maps a job ID to its latest successful run ID under `health` in the scheduler inventory. Live health remains unverified.
- Preview `rollback` to restore the most recent installation. Review the plan and repeat with its fingerprint. An unfinished journal blocks new mutations and runs until rollback. If declarations or registrations diverge, reconcile them before retrying. Keep the private recovery journal local because it can contain original unit payloads.

## Scope

The test fixture in `tests/fixtures/jobs.json` uses schema 2. The CLI reads legacy declarations, state, receipts and queued request evidence only for preview and ownership checks. Calendar reconciliation, live migration and retirement of the previous implementation remain separate decisions.
