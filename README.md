# Agent Jobs

This J1 draft exercises job declarations, admission and recovery on macOS with a simulated scheduler. It renders LaunchAgent property lists and stores registrations in a disposable workspace. It never calls launchctl. The runner executes the declared program locally, so use only trusted synthetic fixtures.

## Install

### Standalone from source

Use Rust 1.93 or later from the repository root. Put Cargo's binary directory (normally `$HOME/.cargo/bin`) on `PATH`.

```sh
cargo install --locked --path crates/ajob --bin ajob
command -v ajob
ajob --help
```

### Suite availability

The [Agent Suite catalog](https://github.com/STAIxBWLB/agent-suite/blob/main/catalog/v1.toml) does not yet include `ajob`. If you have Suite installed, check `asuite list` for the IDs supported by your version. Use the source build until a release and catalog entry are available.

## Migrate synthetic schedules

- Run `import maru` with an explicit `--workspace` and optionally repeat `--id` to restrict the selection. Inspect the units, exclusions and fingerprint. Only a matching `--confirm` applies the reviewed selection.
- The preview reads schema 2 declarations from `.maru/jobs.json`. A job's `agentEnabled` value in `.maru/jobs-state/<id>.json` takes precedence over the declaration. Unreadable state, conflicting registrations, pending requests and uncertain runs hold the affected job for review. Disabled, retired and calendar reconciliation jobs stay out of the selection.
- Confirmation retires the selected main and guard registrations, disables both legacy flags, writes `.ajob/jobs.toml` and carries over the last success and installation baseline before enabling replacements. The private journal records the original files. Keep it with the workspace for ownership checks and rollback.
- Confirmed import and rollback take Maru's run, manual request, state and receipt locks in job ID order. A busy lock stops the change immediately. Wait for the writer to finish, then preview again. ajob rechecks the fingerprint under these locks and holds them through publication and recovery. Writers that bypass the locks or replace their files are outside this guarantee.
- An automatic request cannot replay an interrupted fire. Use `run` for an explicit retry once the launcher and child are both confirmed gone. Missing or uncertain process identity blocks the retry. A later successful run settles the interruption. If the child identity is missing, wait for the launcher to finish. If the launcher exits without recording the child identity, ajob cannot clear this hold. Both execution and rollback remain blocked. Keep the receipt and review the process list, job logs and any external effects with the workspace owner.
- Receipts distinguish `disabled`, `skipped_active`, `deduplicated` and `interrupted` from executed jobs. Any process exit records `exited` and its exit code. Log, spawn and wait errors record `failed`. Verification is separate from exit status.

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
- `install` and `start` both register enabled explicit jobs in this simulation. An externally owned schedule requires `externalLabel` and, when applicable, `externalGuard` matching the observed registrations. The fixture builder in `crates/ajob/tests/workspace/main.rs` demonstrates the inventory format.
- Use the same executable and workspace with `run demo` for manual execution or `exec demo` for a scheduler invocation. The workspace guard invokes `tick` for missedFire jobs. Recovery is sequential, so a long-running child delays later jobs in the same tick.
- Relative commands and log directories resolve from the workspace. Arguments containing `/` or starting with `.` resolve there too, except flags and URLs. Leading `~` and `~/` expand against the home directory, including each colon-separated environment segment. The runner sets `WORKSPACE_CONFIG` to the workspace's `workspace.config.yaml`.
- Child output appends to `stdout.log` and `stderr.log` in `logs.dir`. These private files (0600) can contain secrets. A log open failure, including a symlinked file, records a failed attempt without launching the program.
- Admission keeps up to 100 receipts per job in `.ajob/receipts.json`. It evicts settled skips before execution records, oldest first within each group, and refuses admission if it cannot make room. The success ledger in `.ajob/state.json` is separate from verification.
- `status` separates confirmed jobs, deferred IDs and drift. `doctor` exits unsuccessfully for drift or missing evidence. Synthetic health evidence maps a job ID to its latest successful run ID under `health` in the scheduler inventory. Live health remains unverified.
- Preview `rollback` to restore the most recent installation. Review the plan and repeat with its fingerprint. An unfinished journal blocks new mutations and runs until rollback. If declarations or registrations diverge, reconcile them before retrying. Keep the private recovery journal local because it can contain original unit payloads.
- To change an installed declaration, save your edits separately and restore the original declaration file exactly. Roll back any later installations in reverse order, then roll back this installation. Apply the edits and preview installation again.
- An interrupted run permits rollback once its receipt has a finish time and both the launcher and child are confirmed gone. A failed manual retry does not prevent rollback. The interruption remains in the receipt history to prevent automatic replay on reimport.
- Rollback restores the original Maru state bytes, so Maru may run a fire that ajob completed after import. Reimport into ajob preserves the newer success evidence.

## Scope

The test fixture in `tests/fixtures/jobs.json` uses schema 2. Calendar reconciliation, live migration and retirement of the previous implementation remain separate decisions.
