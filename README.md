# Agent Jobs

ajob previews macOS LaunchAgents and Linux systemd user services and timers. Confirmation changes only a simulated scheduler inventory inside the workspace. It never calls `launchctl` or `systemctl`. The runner does execute local programs, so use trusted synthetic fixtures.

## Preview a Linux user timer

Start with an empty simulated inventory as in the explicit job example below. A schema 2 declaration in `.ajob/jobs.toml` can use the following fields.

```toml
schema = 2
[[jobs]]
id = "report"
title = "Report"
heavy = true
timeoutSeconds = 90
program = { command = "scripts/report", secretEnv = { TOKEN = "example/report#TOKEN" } }
schedule = { cron = "15 9,18 * * 1-5", timeZone = "Asia/Seoul" }
logs = { dir = "logs" }
```

```sh
ajob --workspace "$demo" --scheduler systemd install --id report
ajob --workspace "$demo" next report --after 1767225600 --count 3
```

- Use `--scheduler systemd` consistently for plans, confirmations, execution and health checks. The default is `launchd`. Each simulated Linux registration pairs `<label>.service` in `contents` with `<label>.timer` in `timer`. Confirmation covers both files, including the workspace guard. Disabled jobs stay excluded.
- Choose either `hour` and `minute` with optional `daysOfWeek`, or a five-field numeric cron expression. Fields are minute, hour, day of month, month and weekday. Use lists, inclusive ranges, wildcards and steps on ranges or wildcards. Sunday is 0 or 7 in cron.
- Following Cronie, ajob treats a day field starting with `*`, including a step such as `*/2`, as unrestricted when combining the two day fields. If either is unrestricted, the date must match both fields. If neither is unrestricted, either field can match. For example, `0 0 */2 * 1` runs at midnight on Mondays that fall on odd days of the month.
- `timeZone` accepts an IANA name. Omission uses host local time. LaunchAgent rendering requires the original local calendar format and rejects cron or explicit zones. The `next` command returns 1 to 100 calendar timestamps in Unix seconds strictly after the given instant. It excludes interval and load triggers. Receipts and recovery use the same calendar. A skipped local minute has no occurrence and a repeated minute uses its first occurrence.

## Execution limits

- A heavy job passes through `dot admit --json --wait 0s` once. On deferral, `run`, `exec` and `tick` exit 1 without resolving secrets or starting the deferred payload. Check the receipt's `processOutcome` to distinguish a deferral (`deferred`, code 75) from a payload that ran and returned an error (`exited`, even for code 75). An automatic fire is not retried after deferral. You can run the job manually. Deferring a manual request leaves a pending calendar fire due. Subsequent interval occurrences are separate requests.
- The admitted supervisor checks the declaration, registrations and one-use ticket before spawning. A positive `timeoutSeconds` starts with the payload command, including any secret wrapper, after admission. On timeout ajob terminates its dedicated Unix process group, waits for the direct child and records `timed_out`. Descendants that create a new session or leave the group are outside that guarantee.
- `program.secretEnv` maps variable names to secret IDs or `ID#KEY` references. The runner passes references to `asuite secrets exec --env VAR=ID[#KEY] -- command` inside admission. Plans list key names only. Do not put credentials in literal `program.env` values, command arguments or declarations. Child output can contain secrets and stays in the private job logs.
- The test suite uses isolated `dot` and `asuite` substitutes and requires Python 3 at `/usr/bin/python3` for the process-group fixture. It does not contact providers or activate timers.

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
- Receipts distinguish `disabled`, `skipped_active`, `deduplicated` and `interrupted` from executed jobs. Ordinary process exits record `exited` and the native exit code if available. Log, spawn and wait errors record `failed`. Verification is separate from exit status.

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
- Rollback restores the original Maru files. Each import keeps a versioned success record per migrated job in the private rollback journal, bound to the installed job revision. Only a successful run changes it, and ajob writes it before the job state and before the receipt is marked settled, so an unsettled receipt is never evicted. When that record proves a success that covers a newer fire than the original Maru state, rollback writes only that `lastSuccessAt` and `lastSuccessFireAt` pair into the restored state and keeps every other field, so Maru skips that same fire and runs the next one. A manual success counts, because both runners record the fire it covers when the run is admitted. Failures, skips, deferred and interrupted runs never count, and newer Maru success is never replaced. If Maru had no state file for the job, rollback creates one holding only that pair. Maru reads missing fields as defaults and falls back to the manifest for `agentEnabled`, so only the success check changes and disabled jobs stay disabled. With no new success, rollback restores the original bytes exactly, including a missing file. The preview lists any carried fire under `carried_success`.
- Rollback stops before any write when the evidence is missing or contradicts itself: the job state has no entry for the job, its success pair differs from the record (for example after a lost, recreated or restored state file), the latest recorded success cannot be tied to the installed job or has inconsistent times, a settled receipt shows a stronger success than the record or the success seeded at import, or the original Maru state cannot be read. To recover, compare `.ajob/state.json` with `.ajob/receipts.json` and `.ajob/recovery.json`, or restore `.ajob/state.json` from a copy saved after the job's last run, then preview rollback again. A success that Maru's own receipts proved before import is not a new success. While it covers the job's most recent due fire and the original Maru state does not, rollback refuses, because restoring would let Maru repeat that fire. Once the next fire is due, rollback restores the original bytes. A journal written before the success record existed is accepted only when no run has been recorded since import and any local entry still matches the import, including its last run time. Such a journal cannot tell a failed activation from an interrupted rollback, so it gets the same check. Rollback after a failed or interrupted import that never applied, with a success record, restores the original unchanged.

## Scope

The test fixture in `tests/fixtures/jobs.json` uses schema 2. Calendar reconciliation, live migration and retirement of the previous implementation remain separate decisions.
