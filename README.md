# Agent Jobs

ajob previews macOS LaunchAgents and Linux systemd user timers. Simulation is the default. Only `--live` uses the host scheduler, except that `ajob mcp` and `ajob jobs` query it for a live workspace. The runner executes local programs even in simulation, so use trusted fixtures.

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
- `timeZone` accepts an IANA name. Omission uses host local time. The `next` command returns 1 to 100 calendar timestamps in Unix seconds strictly after the given instant. It excludes interval and load triggers. Receipts and recovery use the same calendar. For a named zone, they use the time zone rules built into ajob, and systemd uses those of the host. After a recent change of the rules, the times can differ until ajob is updated. A skipped local minute has no occurrence and a repeated minute uses its first occurrence.
- LaunchAgents require a local hour and minute. For cron or explicit zones, `status` and `doctor` report the job as failed (`drift` in JSON) and continue checking other jobs. `doctor` exits with failure. An unfiltered plan lists unsupported jobs under `excluded` and keeps eligible jobs. Naming an unsupported job with `--id` fails, as does a failure to render the workspace guard.

## Sequential steps

In schema 2, choose one `program` or a nonempty list of `steps`. Each step needs a unique ID using the job ID rules (lowercase ASCII letters, digits and hyphens, excluding `guard`). Keep job fields above the first `[[jobs.steps]]` table.

```toml
schema = 2
[[jobs]]
id = "pipeline"
title = "Prepare a proposal"
heavy = true
timeoutSeconds = 3600
schedule = { hour = 4, minute = 30 }
logs = { dir = "logs/pipeline" }

[[jobs.steps]]
id = "collect"
program = { command = "scripts/collect" }
onFailure = "continue"

[[jobs.steps]]
id = "propose"
program = { command = "scripts/propose", secretEnv = { TOKEN = "example/propose#TOKEN" } }
timeoutSeconds = 1200
skipUnchanged = { paths = ["inbox/pending"] }
cooldown = { exitCodes = [42], seconds = 10800 }
```

Preview with `install`. The plan lists each step's command, environment keys, failure policy, timeout and guards under `steps` by job ID. Arguments, environment values and secret references stay private. The scheduler still invokes `ajob exec` once for the job. Steps share one admission and run in declaration order. A deferred admission leaves every step `not_started`.

- A listed nonzero exit code starts a cooldown when the step finishes. Use positive seconds and exclude 75, which admission reserves for deferral. A payload exiting 75 is still an ordinary unsuccessful exit. Until `cooldownUntil` (Unix seconds), the step stays `cooling_down` and counts as a failure.
- After the cooldown check, `skipUnchanged` compares workspace-relative file and directory inputs with the last successful fingerprint. ajob hashes relative paths, sizes and contents of regular files in sorted order. Use relative paths without `..`. Installation refuses a selected path if it or an ancestor links outside the workspace. During execution, missing inputs, read errors and links outside the workspace cause that step to run without saving a fingerprint. Other jobs remain available. Only exit 0 saves the pre-execution fingerprint, so a step that changes its inputs can run again on the next fire. A match records `skipped_unchanged` and proceeds. Local guard state in `.ajob/step-*.json` is keyed by job id and step id, so an active cooldown survives any edit to the step, including its `cooldown` settings. Removing `cooldown` from a step lifts an active cooldown. The stored fingerprint stays bound to the step declaration, so any edit to a step forces one run. Once a state file exists, a run of that step without `cooldown` or `skipUnchanged` still rewrites it, so a removed cooldown or an old fingerprint does not come back when the setting is restored. Before a step launches, ajob clears any stored fingerprint or cooldown end for it, so a failed state write after the run costs at most one extra run or one cooldown that is not applied. State that cannot be read, such as a linked file, a directory or invalid JSON, stops the step before launch. State written by 0.2.0 under the old file names is neither read nor migrated: after the upgrade a step loses an active cooldown or stored fingerprint once. ajob never deletes step state, so removed or renamed steps and 0.2.0 files leave small unused files in `.ajob/`, and a new step that reuses the id of a removed one inherits any cooldown still stored for that id.
- Keep the workspace root, `.ajob` and directories containing the job logs out of `skipUnchanged.paths`. The runner updates receipts and logs during execution, so including them can trigger the step on every fire.
- The default `onFailure = "stop"` leaves later steps `not_started`. Use `"continue"` to run them. The first failure determines the run result. ajob never retries a step or a failed or deferred scheduled fire. A later interval is a separate occurrence.
- A step's positive timeout cannot exceed the job timeout. The remaining job budget after admission also caps each step. A timeout or interrupt stops the current process group and prevents later steps from starting, even with `"continue"`. If the run stops before a step launches, that step and all later steps stay `not_started`. If the runner confirms that no payload launched before an interrupt, a new manual run can start immediately. Uncertain child ownership still blocks a new run.
- Run receipts list step IDs, outcomes, exit codes, times and any cooldown end. `status --json` shows the latest completed execution or deferral by job ID. Duplicate, disabled and overlapping requests leave these results visible. Each launched step appends both output streams to its own private `<step-id>.log` in `logs.dir`. Choose a separate log directory for each job. Logs can contain secrets.

## Execution limits

- A heavy job passes through `dot admit --json --wait 0s` once. On deferral, `run`, `exec` and `tick` exit 1 without resolving secrets or starting the deferred payload. Check the receipt's `processOutcome` to distinguish a deferral (`deferred`, code 75) from a payload that ran and returned an error (`exited`, even for code 75). An automatic fire is not retried after deferral. You can run the job manually. Deferring a manual request leaves a pending calendar fire due. Subsequent interval occurrences are separate requests.
- The admitted supervisor checks the declaration, registrations and one-use ticket before spawning. A positive `timeoutSeconds` starts with the payload command, including any secret wrapper, after admission. On timeout ajob terminates its dedicated Unix process group, waits for the direct child and records `timed_out`.
- During a timed run, INT, TERM or HUP stops the payload group, including through `dot admit`. The runner records `interrupted` with the child identity and exits by the original signal. The same scheduled fire stays on hold. A manual retry is possible once both processes are confirmed gone. Signals already ignored stay ignored. Signals that the launcher only blocks are handled. If the system refuses to stop the payload or a process in its group, or one is still running 10 seconds after SIGKILL, the runner reports that on stderr and records `interrupted`, with the same hold. The runner does not track a group member that outlives the direct child. The runner cannot handle SIGKILL or stop descendants that leave the group.
- The runner searches its own `PATH` for `dot` and `asuite`, then `$HOME/.local/bin`, `/opt/homebrew/bin` and `/usr/local/bin`. Plans report nonblocking `warnings` by job when a required tool is missing from those fallback directories and `/usr/bin` and `/bin`. Rendered units leave `PATH` unchanged.
- `program.secretEnv` maps variable names to secret IDs or `ID#KEY` references. The runner passes references to `asuite secrets exec --env VAR=ID[#KEY] -- command` inside admission. Plans list key names only. Do not put credentials in literal `program.env` values, command arguments or declarations. Child output can contain secrets and stays in the private job logs.
- The test suite uses isolated `dot` and `asuite` substitutes and requires Python 3 at `/usr/bin/python3` for the process-group fixture. It does not contact providers or activate timers.

## Install

### Verify a release archive

When a release is available, download the matching `ajob-<tag>-<target>.tar.gz` and `.sha256` from [Releases](https://github.com/STAIxBWLB/agent-jobs/releases). Choose `aarch64` for arm64 or `x86_64` for Intel/AMD. The platform suffix is `apple-darwin` for macOS or `unknown-linux-gnu` for Linux with glibc 2.17 or later.

Set `tag` and `target` to the downloaded version and platform. In the download directory verify both the checksum and GitHub attestation, then install the CLI in a directory on your PATH.

```sh
set -eu
stem="ajob-${tag}-${target}"
if command -v sha256sum >/dev/null; then
  sha256sum -c "$stem.sha256"
else
  shasum -a 256 -c "$stem.sha256"
fi
gh attestation verify "$stem.tar.gz" --repo STAIxBWLB/agent-jobs
unpack=$(mktemp -d)
tar -xzf "$stem.tar.gz" -C "$unpack"
mkdir -p "$HOME/.local/bin"
install -m 755 "$unpack/ajob" "$HOME/.local/bin/ajob"
"$HOME/.local/bin/ajob" --version
```

Keep the included `LICENSE` with the binary when redistributing it. `console/plugin.ts` is the panel for Agent Console and runs the `ajob` beside its directory. The command line does not need it.

### Standalone from source

Use Rust 1.93 or later from the repository root. Put Cargo's binary directory (normally `$HOME/.cargo/bin`) on `PATH`.

```sh
cargo install --locked --path crates/ajob --bin ajob
command -v ajob
ajob --help
```

### Suite availability

The [Agent Suite catalog](https://github.com/STAIxBWLB/agent-suite/blob/main/catalog/v1.toml) lists `ajob` as an opt-in release tool: once an Agent Suite release ships that catalog, `asuite install ajob` installs the latest `ajob` release at or above the catalog pin, and `asuite install ajob --version <version>` installs an exact one. `asuite install --all` leaves it out. Installation never runs a job or registers a timer. Releases up to 0.3.0 have no manifest and are installed as a binary only. Later releases answer `ajob manifest --json`, which names the MCP server and, after 0.4.0, the console panel. Suite 0.1.44 registers it only on a named `asuite sync --tools ajob`; the default sync leaves it out. That registration cannot name a workspace yet, so the server takes the directory the host starts it in. A workspace setting and the registration of the panel are separate work in Agent Suite. Timers follow a Suite update as described in [Update a Suite installation](#update-a-suite-installation).

### Cut a release

1. Update the workspace version, the lockfile and the version in `console/plugin.ts` together, and write `release-notes/v<version>.md`. The GitHub release starts with that file, so put a change that breaks scripts first. Without the file the release build fails. That PR runs the release build and smoke jobs for all four targets; review them before merging. For local checks, run `cargo fetch --locked`, `cargo build --locked --release --bin ajob` and `scripts/test-release.sh target/release/ajob`. These checks use synthetic CI and signing results. Packaging reads the linked crates' notices and the Rust standard library notice offline. When changing the toolchain, update the matching notice in `licenses/`.
2. The release requires a successful `ci.yml` run on the same Git tree. PR CI tests the PR head. If `main` moved after PR CI, run `ci.yml` on the commit to be tagged first. After separate release approval, tag the reviewed commit with `v` followed by the workspace version and push that tag. A suffix such as `-rc.1` keeps the draft unpublished.
3. Never move a release tag once pushed. The workflow builds and tests each archive, including offline Linux checks on glibc 2.17. It verifies the tested digests, attests the archives, uploads a draft and compares all eight downloaded files byte for byte. Retry a partial upload by rerunning the workflow for the same tag. It replaces matching draft assets and stops if the release is already published.
4. Only a stable tag with both macOS binaries signed and notarized can publish automatically. Without Apple signing values, the notes explain why the release remains a draft. Partial signing configuration fails the build. Pull requests run read-only builds and smoke tests without signing.

## Register user timers

Use a workspace with explicit jobs in `.ajob/jobs.toml` and no scheduler inventory for the first live installation. An existing inventory with no `backend` is simulated. There is no conversion between modes. Keep the executable and workspace at stable paths. An `ajob` that Agent Suite installed registers the Suite launcher, `<suite home>/bin/ajob`. Any other `ajob` registers its own path.

1. On macOS preview with `ajob --workspace "$workspace" --live --scheduler launchd install`. On Linux use `--scheduler systemd`. Use `--id` to restrict the selection. `start` follows the same procedure.
2. Check the units, file paths, observed registrations, warnings and exclusions. The preview queries the manager without changing it. To register the jobs, repeat the command with `--confirm` followed by its fingerprint. A changed observation requires a fresh preview. A job may start immediately after confirmation.
3. With the same workspace, `--live` and scheduler, use `status` or `doctor` to inspect drift (see [Read the report](#read-the-report)). Both check files, loaded state and the registered executable path. Moving that executable causes drift. Replacing it in place preserves the registration. A healthy job needs a successful latest execution from the calendar or recovery guard. A manual run alone cannot establish health.
4. Preview `rollback` with the same flags and confirm its fingerprint to remove the most recent installation. Roll back stacked changes in reverse order. Active and uncertain runs must be reconciled first.

If a registered unit loses its file, rollback cannot verify ownership. Check that the label belongs to this workspace before running the exact command printed by the refusal. On macOS it boots out that label. On Linux it disables the timer or, if the timer file is gone, removes its matching wants link, stops the timer if active and reloads the user manager. Wait for removal, then preview `rollback` again and confirm the new fingerprint. A foreign file or link still blocks removal.

The manager must be in an absolute directory on `PATH`. ajob skips relative and empty entries, which would lead into the current directory. Each command has a five-second limit. macOS uses the current GUI domain and `~/Library/LaunchAgents`. Linux uses `$XDG_CONFIG_HOME/systemd/user` or `~/.config/systemd/user`. User timers may stop at logout without lingering. ajob never changes lingering or overrides launchd's disabled state.

Keep `.ajob/recovery.json` private and intact. ajob journals registrations before modifying the host, installs the guard last and publishes the inventory after checking loaded state. Early invocations wait for the workspace lock. If automatic removal fails, new runs and changes stay blocked. Resolve the reported manager or ownership problem and preview `rollback` again. Preserve foreign files and symlinks for inspection. Use the original home and configuration paths during recovery.

Live mode excludes Maru imports, external registrations and simulation-only health or failure injection. Pull requests and `scripts/check.sh` use fake managers and temporary homes. Only a manual dispatch of `ci.yml` with `live` selected runs `scripts/live-check.sh` on disposable GitHub-hosted runners. It checks a real calendar fire, health, rollback and missing-file recovery. The Ubuntu workflow enables lingering for that runner only.

### Update a Suite installation

Timers that name the Suite launcher run the version that is current when they fire. After `asuite update ajob` there is nothing to register again. A run keeps the version it started with until it ends. If the launcher is missing, commands that compare or create registrations stop and name its path. Repair the Suite installation first.

ajob 0.4.0 and 0.5.0 registered the path of their own version, such as `<suite home>/pkgs/ajob/0.5.0/ajob`. A later version treats such a registration as matching while that file exists, and the jobs keep running on the old version. `doctor` shows one warning with the command that moves them, or says that other failed registrations must be settled first:

1. Preview `install` without `--id`. `moves` names each registration and the version it runs now. Other installs, starts and imports wait until the move is done. The move itself waits until every other difference that `doctor` reports for an ajob registration is settled.
2. Confirm the fingerprint. ajob removes and registers each job in turn, then the guard. Run state and evidence stay as they are. If a step fails, the earlier registrations are restored. If ajob itself is stopped, runs are blocked and `doctor` prints `rollback`, which restores them. Runs also stay blocked if the scheduler refuses both the new and the earlier registration, for example of the guard. Fix the error that it reports, then preview and confirm `rollback`.
3. The move is refused while a run is open, and when a job has a calendar fire in the last 30 seconds or the next 60. On systemd, ajob also asks the user manager through `busctl` when each active timer fires next, and refuses the move if it gets no time. The 30 seconds always follow the time zone rules built into ajob. It also has to finish within 60 seconds, or the earlier registrations are restored. Retry it later. A job that fires every minute never has such a gap, and very many jobs may not fit in 60 seconds: roll the jobs back with the version that installed them and install them again. The timer of a job without `timeZone` does not follow `TZ`. If `TZ` is set to anything but the zone that `/etc/localtime` links to, the move is refused. Retry with `env -u TZ`. If a run was interrupted and its processes are gone, run that job once to settle it. This is not needed when the executable that its registration names is gone too, because such a run does not stop the move. Rolling back a move makes the same checks once, when it starts, and has no time limit, because it cannot stop halfway.
4. Restart `ajob mcp` servers that still run an older version. They report the launcher as drift. Reload a console page that was open during the update.

Registering a job again has effects that the preview of a move and of its rollback warns about:

- A `repeat` job with `runAtLoad` starts at most once, as at login, and its recovery interval starts from zero. This start can be skipped, for example if the run of its last fire was interrupted or, without a recovery interval, deferred.
- A `missedFire` job with `runAtLoad` starts only if its last fire is not covered, but then without waiting for its recovery interval.
- The recovery interval of any other `repeat` job also starts from zero, so its next interval start comes up to one interval later. Calendar fires are not affected.

Timers wait while a move or its rollback runs. A rollback, including the one after a failed move, cannot stop halfway. If it ends more than 60 seconds after the change began, it can miss a calendar fire. This applies whenever a move runs out of its 60 seconds, because restoring the earlier registrations comes after that. If ajob is killed while it writes that a move is complete, a move that ran slightly over its 60 seconds can stay in place. Its registrations are whole, so there is nothing to restore.

The recovery of a fire that was missed before the move is not protected. A new guard starts counting its 60 seconds again and runs due jobs one after another, so the recovery can come later. If the next fire of the job comes first, the missed fire is not recovered. This mostly concerns `missedFire` jobs that fire every few minutes.

Move the registrations before the next update. `asuite gc` keeps the current and the previous version and does not look at timers, so a second update lets it remove the version they name. Those jobs then no longer run, and `doctor` reports them as failed with the same command.

To return to an older release, first preview and confirm `rollback` with the newer one, then change the version. Versions up to 0.5.0 report registrations of the launcher as drift. The rollback of a move restores registrations that name the old version, so it is refused if that version is gone. The refusal prints two `asuite install` commands. The first brings the old version back but also makes it current, and the second makes this version current again. Run them together: a timer that fires between them starts the old version, which refuses launcher registrations. Roll back with an ajob that Agent Suite installed, because another one cannot check what it would restore.

## Read the report

`status` and `doctor` print a report for people. Problems come first with the next command when ajob knows it, then one row for each job. `doctor` ends with a summary. Suggested commands only preview a change. When another owner or an open run blocks an install, the report gives that reason instead of a command.

| State | Meaning |
| --- | --- |
| `healthy` | Registered as declared, and the due run succeeded or no run was due |
| `warning` | Healthy by the latest run, but the scheduled run for the due fire failed |
| `unknown` | Healthy by the latest run, but nothing proves the due fire |
| `failed` | Drift, or no matching evidence of a successful run |
| `deferred` | Not managed by ajob yet, or disabled. Not counted in the summary |

- Add `--json` when a program reads the output. All other commands always print JSON and accept the flag. ajob 0.3.0 and earlier print this JSON without the flag.
- `--color=always` or `--color=never` overrides `NO_COLOR`, `FORCE_COLOR` and `CLICOLOR`. By default only a terminal gets color. JSON is never colored. Without a UTF-8 locale, or with `--ascii`, markers are ASCII.
- `status` exits 0 whatever it finds. `doctor` exits 1 when the summary shows a failure, but not for warnings or unknowns alone. Errors go to stderr as `ajob: <command>: <reason>` and exit 1. A terminal shows a failure marker before the line, and only that marker is colored. An invalid command line exits 2. A standard output that cannot be written, such as a file opened only for reading, is an error for every command. If a change was already applied, the error says so; do not repeat the command. When a heavy run could not store an earlier write but its final receipt is stored, the reason goes to stderr as `ajob: <job>: <reason>` and the exit code is that of the run.

## Query from an agent

`ajob mcp` serves three read-only MCP tools on stdin and stdout. Register it with `--workspace`, or start it in the workspace directory:

```sh
ajob --workspace /absolute/workspace mcp
```

| Tool | Arguments | Result |
| --- | --- | --- |
| `ajob_status` | none | The object of `status --diagnose --json` |
| `ajob_next` | `id`, optional `after` (Unix seconds) and `count` (1 to 100, default 5) | The next calendar occurrences of one job |
| `ajob_receipts` | `id` | The latest 20 receipts of one job, newest first, without process identities |

- Each successful result also names the `mode` (`live` or `simulated`) and `scheduler`. Both come from the workspace at each call, so `--live` is refused. `--scheduler` only matters for a simulated workspace where ajob has registered nothing yet.
- No tool changes the workspace or a registration, or starts a job. A live `ajob_status` queries the host scheduler.
- Results leave out environment values, secret references, command lines and log text. An error the host reports for a registration is replaced by the `ajob doctor` command that shows it.
- The workspace is locked only while a call reads it. When another ajob process holds it for more than 2 seconds, the call reports a busy workspace. Retry it later. Calls run one after another, and the 2 seconds count from the start of each one.
- Start the server from the same `ajob` that installed the timers. A registration names its path, or the Suite launcher for a Suite installation, so a server from another installation reports it as drift.
- Name the workspace directory itself. A link to it is refused at the start, but a parent directory may be a link.
- If the workspace directory is moved or replaced, by a link or by another directory, calls are refused until the original is back or the server is restarted. A call that is already running reads only the original directory. This does not cover another process of the same user that swaps `.ajob` or `.maru` inside the workspace during a call.
- Arguments that do not fit the input schema come back as a tool result with `isError`. Malformed requests and unknown tools are JSON-RPC errors.
- The server speaks MCP 2026-07-28 without a handshake and 2025-11-25, 2025-06-18 and 2024-11-05 with one. It does not offer 2025-03-26, which requires JSON-RPC batches.

## Migrate synthetic schedules

- Run `import maru` with an explicit `--workspace` and optionally repeat `--id` to restrict the selection. Inspect the units, exclusions and fingerprint. Only a matching `--confirm` applies the reviewed selection.
- The preview reads schema 2 declarations from `.maru/jobs.json`. A job's `agentEnabled` value in `.maru/jobs-state/<id>.json` takes precedence over the declaration. Unreadable state, conflicting registrations, pending requests and uncertain runs hold the affected job for review. Disabled, retired and calendar reconciliation jobs stay out of the selection.
- Confirmation retires the selected main and guard registrations, disables both legacy flags, writes `.ajob/jobs.toml` and carries over the last success and installation baseline before enabling replacements. The private journal records the original files. Keep it with the workspace for ownership checks and rollback.
- Confirmed import and rollback take Maru's run, manual request, state and receipt locks in job ID order. A busy lock stops the change immediately. Wait for the writer to finish, then preview again. ajob rechecks the fingerprint under these locks and holds them through publication and recovery. Writers that bypass the locks or replace their files are outside this guarantee.
- An automatic request cannot replay an interrupted fire. Use `run` for an explicit retry once the launcher and child are both confirmed gone. Missing or uncertain process identity blocks the retry. A later successful run settles the interruption. If the child identity is missing, wait for the launcher to finish. If the launcher exits without recording the child identity, ajob cannot clear this hold. Both execution and rollback remain blocked. Keep the receipt and review the process list, job logs and any external effects with the workspace owner.
- Receipts distinguish `disabled`, `skipped_active`, `deduplicated` and `interrupted` from executed jobs. Ordinary process exits record `exited` and the native exit code if available. Log, spawn and wait errors record `failed`. Verification is separate from exit status.

## Check the workspace

Run `scripts/check.sh` with Rust 1.93.0, rustfmt and Clippy. CI runs the same checks on macOS and Ubuntu. The integration tests create temporary workspaces, run synthetic commands and exercise the CLI across process boundaries.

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
- Use the same executable and workspace with `run demo` for manual execution or `exec demo` for a scheduler invocation. The workspace guard invokes `tick` for missedFire jobs. Recovery is sequential, so a long-running child delays later jobs in the same tick. A failure is reported on stderr before the next job starts.
- Relative commands and log directories resolve from the workspace. Arguments containing `/` or starting with `.` resolve there too, except flags and URLs. Leading `~` and `~/` expand against the home directory, including each colon-separated environment segment. The runner sets `WORKSPACE_CONFIG` to the workspace's `workspace.config.yaml`.
- Child output appends to `stdout.log` and `stderr.log` in `logs.dir`. These private files (0600) can contain secrets. A log open failure, including a symlinked file, records a failed attempt without launching the program.
- Admission keeps up to 100 receipts per job in `.ajob/receipts.json`. It evicts settled skips before execution records, oldest first within each group and the run that decides the `failure` of `jobs` last, and refuses admission if it cannot make room. The success ledger in `.ajob/state.json` is separate from verification.
- `status --json` separates confirmed jobs, deferred IDs and drift. `doctor` exits unsuccessfully for drift or missing evidence. Synthetic health evidence maps a job ID to its latest successful run ID under `health` in the scheduler inventory. Live health remains unverified.
- With `--json`, `status --diagnose` and `doctor --diagnose` add a `diagnosis` for each job. The rest of the JSON and the exit codes stay the same. The human report always uses this data.
  - `inventory` is `aligned`, `drift` or `unregistered`. A job without an ajob registration is `unregistered`, even when `drift` lists its missing unit. An unfinished run does not change it.
  - `fire` describes the latest calendar occurrence. Its `outcome` comes from a calendar or recovery receipt for that occurrence and is `unknown` without one. Manual runs do not count.
  - `verification.state` is `verified` only when that run exited 0 with the current declaration, and the ledger and job state agree. It is `failed` when that run failed, timed out or exited with a status other than 0. It is `unknown` in every other case, including a deferred, deduplicated, interrupted or cooling-down run. `reason` names the cause. `verified` does not mean that the job's output was checked. `verificationOutcome` reports that separately.
- Preview `rollback` to restore the most recent installation. Review the plan and repeat with its fingerprint. An unfinished journal blocks new mutations and runs until rollback. If declarations or registrations diverge, reconcile them before retrying. Keep the private recovery journal local because it can contain original unit payloads.
- To change an installed declaration, save your edits separately and restore the original declaration file exactly. Roll back any later installations in reverse order, then roll back this installation. Apply the edits and preview installation again.
- An interrupted run permits rollback once its receipt has a finish time and both the launcher and child are confirmed gone. A failed manual retry does not prevent rollback. The interruption remains in the receipt history to prevent automatic replay on reimport.
- Rollback restores the original Maru files. Each import keeps a versioned success record per migrated job in the private rollback journal, bound to the installed job revision. Only a successful run changes it, and ajob writes it before the job state and before the receipt is marked settled, so an unsettled receipt is never evicted. When that record proves a success that covers a newer fire than the original Maru state, rollback writes only that `lastSuccessAt` and `lastSuccessFireAt` pair into the restored state and keeps every other field, so Maru skips that same fire and runs the next one. A manual success counts, because both runners record the fire it covers when the run is admitted. Failures, skips, deferred and interrupted runs never count, and newer Maru success is never replaced. If Maru had no state file for the job, rollback creates one holding only that pair. Maru reads missing fields as defaults and falls back to the manifest for `agentEnabled`, so only the success check changes and disabled jobs stay disabled. With no new success, rollback restores the original bytes exactly, including a missing file. The preview lists any carried fire under `carried_success`.
- If only a pre-import receipt proves success for the most recent scheduled fire, rollback refuses while restoring the original state would let Maru repeat that fire. A covering installation baseline also prevents replay. Once the next uncovered fire is due, preview rollback again. With no new success, rollback restores the original bytes.
- New imports record an explicit versioned entry for each migrated job before activation. A failed activation can restore the original files. An interrupted rollback resumes from its saved decision after validating it against the job revisions and success records.

### Manual recovery

Automatic rollback and recovery refuse **every import journal without versioned success evidence**, even if no run is visible, activation failed, or rollback already started. The same protection applies to incomplete or inconsistent evidence and an unexpectedly missing original Maru state file. Installations that did not migrate jobs are unaffected.

1. Keep the original files and backups. Preserve the private journal and both runners' state and receipt files.
2. Compare `.ajob/recovery.json`, `.ajob/state.json`, `.ajob/receipts.json` and the state and receipt histories in `.maru/jobs-state/` with the job's external effects. Check which scheduled fires actually completed.
3. Verify which runner owns the job using the registrations and enabled flags. Reconcile discrepancies with the workspace owner before reactivating either runner. Never execute the payload to recreate evidence or bypass the guard.

## List jobs for another program

`ajob jobs` is for a program that shows jobs, such as the console panel. It always prints JSON:

```sh
ajob --workspace /absolute/workspace jobs
```

```json
{"api": 1, "mode": "live", "jobs": [{
  "id": "digest", "inventory": "aligned", "dueAt": 1798236000, "outcome": "exited",
  "verification": "failed", "nextAt": 1798322400,
  "failure": {"outcome": "exited", "exitCode": 1, "finishedAt": 1798236004}
}]}
```

- Every value is an ID, a number or a fixed word. Reasons, paths, titles and commands are left out. Times are Unix seconds.
- `inventory` is `aligned`, `drift` or `unregistered`. `dueAt`, `outcome` and `verification` describe the latest due fire, as `status --diagnose --json` does. `nextAt` is `null` for a disabled or retired job.
- `failure` is the latest run that ended, scheduled or manual, when it did not succeed. An interrupted run counts. A run in progress and a request that started nothing do not, so a failure stays until a run succeeds. An attempt that ended before the program was launched, for example because `dot` is missing or a cooldown is active, started nothing. When it was the due fire, `outcome` and `verification` show it. A newer Maru success that an import brings counts too. It is `null` for a job that is disabled, retired or not registered by ajob.
- A job that waits for import from another owner is not listed. Without a scheduler inventory, which is the state before the first live installation and after its rollback, every declared job is `unregistered` and the mode is `null`. The same holds for a directory without `.ajob`, which has no jobs.
- The mode and the scheduler come from the workspace, so `--live` is refused and `--scheduler` changes nothing once a job is registered. When another ajob process holds the workspace for more than 2 seconds, the command fails with exit code 1. An error is a fixed sentence too; `ajob doctor` gives the reason. Releases up to 0.4.0 do not have the command and exit 2.
- Run it from the same `ajob` that installed the timers. A registration names its path, or the Suite launcher for a Suite installation, so another installation reports it as drift.

The console panel in `console/plugin.ts` shows this list for the workspace that Agent Console passes to it, and changes nothing. The route `/#/local/ajob/jobs?id=<job>` opens it at one job. A link can add `workspaceId=<SHA-256 of the workspace path in hex>`: a console that runs with another workspace then shows the hint and no job. Without a workspace, or when the command fails, it shows a fixed hint.

## Scope

Jobs run on macOS and Linux. On Windows only `ajob-core` is built and tested: declarations and schedules work there, and opening a workspace is refused.

The test fixture in `tests/fixtures/jobs.json` uses schema 2. Calendar reconciliation, live migration and retirement of the previous implementation remain separate decisions.
