use super::*;
use crate::child;
use std::time::{Duration, Instant};

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StepReceipt {
    pub id: String,
    pub outcome: Outcome,
    pub exit_code: Option<i32>,
    pub started_at: Option<u64>,
    pub finished_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cooldown_until: Option<u64>,
}

impl StepReceipt {
    pub(super) fn new(step: &Step) -> Self {
        Self {
            id: step.id.clone(),
            outcome: Outcome::NotStarted,
            exit_code: None,
            started_at: None,
            finished_at: None,
            cooldown_until: None,
        }
    }

    fn failed(&self) -> bool {
        !matches!(
            (self.outcome, self.exit_code),
            (Outcome::SkippedUnchanged, _) | (Outcome::Exited, Some(0))
        )
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Guard {
    fingerprint: Option<String>,
    cooldown_until: Option<u64>,
    // Digest of the step declaration the fingerprint belongs to. Optional so
    // that a file without it still loads, with its fingerprint ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    step: Option<String>,
}

// Guard state is keyed by job id and step id, so a cooldown survives edits to
// the step. The fingerprint stays bound to the step declaration: a changed
// command cannot inherit a successful fingerprint from the one it replaced.
// The cooldown end applies only while the step still declares `cooldown`.
impl Guard {
    // `None` means no state file. A read error, a linked file or invalid
    // state is an error, so the caller never mistakes it for no state.
    fn load(root: &Path, file: &str) -> Result<Option<Self>> {
        match Workspace::lock(root)?.read(file)? {
            Some(text) => serde_json::from_str(&text)
                .map(Some)
                .map_err(|_| anyhow::anyhow!("invalid step state, check {file}")),
            None => Ok(None),
        }
    }

    fn check(
        &self,
        run: &Run<'_>,
        step: &Step,
        declared: &str,
        row: &mut StepReceipt,
    ) -> Option<String> {
        let at = (run.clock)();
        if step.cooldown.is_some() && self.cooldown_until.is_some_and(|end| at < end) {
            row.outcome = Outcome::CoolingDown;
            row.cooldown_until = self.cooldown_until;
            return None;
        }
        let paths = &step.skip_unchanged.as_ref()?.paths;
        let input = inputs::fingerprint(run.root, paths, || run.stop().is_some()).ok()?;
        if self.step.as_deref() == Some(declared) && self.fingerprint.as_ref() == Some(&input) {
            row.outcome = Outcome::SkippedUnchanged;
        }
        Some(input)
    }

    fn record(
        root: &Path,
        file: &str,
        step: &Step,
        declared: String,
        row: &mut StepReceipt,
        input: Option<String>,
    ) -> Result<()> {
        let mut next = Self {
            step: Some(declared),
            ..Self::default()
        };
        if row.outcome == Outcome::Exited && row.exit_code == Some(0) {
            next.fingerprint = input;
        } else if let Some(cooldown) = &step.cooldown
            && let Some(code) = row.exit_code.and_then(|n| u8::try_from(n).ok())
            && cooldown.exit_codes.contains(&code)
        {
            next.cooldown_until = row
                .finished_at
                .map(|end| end.saturating_add(cooldown.seconds));
            row.cooldown_until = next.cooldown_until;
        }
        Workspace::lock(root)?.save(file, &next)
    }
}

fn budget(seconds: Option<u64>) -> Duration {
    seconds.map_or(Duration::MAX, Duration::from_secs)
}

struct Run<'a> {
    root: &'a Path,
    job: &'a Job,
    start: Instant,
    limit: Duration,
    clock: &'a dyn Fn() -> u64,
}

impl Run<'_> {
    fn stop(&self) -> Option<Outcome> {
        if child::pending_signal() != 0 {
            Some(Outcome::Interrupted)
        } else if self.start.elapsed() >= self.limit {
            Some(Outcome::TimedOut)
        } else {
            None
        }
    }

    fn step(
        &self,
        step: &Step,
        i: usize,
        r: &mut Receipt,
        publish: &mut impl FnMut(&mut Receipt) -> Result<()>,
    ) -> Result<Option<Outcome>> {
        let row = &mut r.steps[i];
        if let Some(stop) = self.stop() {
            return Ok(Some(stop));
        }
        let mut state = None;
        let file = format!(".ajob/step-{}.json", digest(&(&self.job.id, &step.id))?);
        // Every step reads its state, so unreadable state stops the step
        // before launch instead of passing for no state.
        let loaded = Guard::load(self.root, &file)?;
        let guarded = step.cooldown.is_some() || step.skip_unchanged.is_some();
        if guarded || loaded.is_some() {
            let declared = digest(&(&self.job.id, step))?;
            let guard = loaded.unwrap_or_default();
            let input = guard.check(self, step, &declared, row);
            if let Some(stop) = self.stop() {
                return Ok(Some(stop));
            }
            if row.outcome != Outcome::NotStarted {
                return Ok(None);
            }
            // Clear reusable state before the launch. If the write after the
            // run fails, the next run cannot skip or cool down on old state.
            if guard.fingerprint.is_some() || guard.cooldown_until.is_some() {
                let cleared = Guard {
                    step: Some(declared.clone()),
                    ..Guard::default()
                };
                Workspace::lock(self.root)?
                    .save(&file, &cleared)
                    .with_context(|| format!("cannot clear step state {file}"))?;
            }
            // A step without guards has nothing to add after the run.
            if guarded {
                state = Some((file, declared, input));
            }
        }

        // Clear the previous identity before another spawn. Losing the
        // launcher here must not prove a new, unpublished child is gone.
        let previous_child = r.child.take();
        row.outcome = Outcome::Running;
        let published = publish(r);
        // Only the on-disk launch window needs the identity cleared. Keep
        // the last real child until a successful spawn replaces it.
        r.child = previous_child;
        published.context("cannot publish step start")?;
        if let Some(stop) = self.stop() {
            return Ok(Some(stop));
        }
        let began = Instant::now();
        let remaining = self.limit.saturating_sub(began.duration_since(self.start));
        let allowed = remaining.min(budget(step.timeout_seconds));
        let mut write = Ok(());
        let result = match child::spawn(self.root, self.job, &step.program, Some(&step.id)) {
            Err(error) => Err(error),
            Ok(process) => {
                r.child = Identity::read(process.id());
                r.steps[i].started_at = Some((self.clock)());
                let (published, exit) = wait_while_publishing(r, publish, move || {
                    child::wait_group(process, began, allowed)
                });
                write = published;
                exit
            }
        };
        let row = &mut r.steps[i];
        let (exit, stopped) = child::recorded(result);
        (row.outcome, row.exit_code) = exit;
        row.finished_at = Some((self.clock)());
        let saved = state.map_or(Ok(()), |(file, declared, input)| {
            Guard::record(self.root, &file, step, declared, row, input)
                .context("cannot save step state")
        });
        both(both(write, saved), stopped)?;
        Ok(None)
    }
}

pub(super) fn run_steps(
    root: &Path,
    job: &Job,
    steps: &[Step],
    mut r: Receipt,
    mut publish: impl FnMut(&mut Receipt) -> Result<()>,
    clock: impl Fn() -> u64,
) -> Result<Receipt> {
    let run = Run {
        root,
        job,
        start: Instant::now(),
        limit: budget(job.timeout_seconds),
        clock: &clock,
    };
    r.started_at = Some(clock());
    r.process_outcome = Outcome::Running;
    let mut first_failure = None;
    let mut during = Ok(());
    for (i, step) in steps.iter().enumerate() {
        match run.step(step, i, &mut r, &mut publish) {
            Ok(Some(stop)) => {
                // The stop belongs to the run, not a step that never launched.
                r.steps[i] = StepReceipt::new(step);
                first_failure.get_or_insert((stop, None));
                break;
            }
            Ok(None) => {}
            Err(error) => during = Err(error),
        }
        let row = &mut r.steps[i];
        row.finished_at.get_or_insert_with(&clock);
        if during.is_err() && matches!(row.outcome, Outcome::Running | Outcome::NotStarted) {
            row.outcome = Outcome::Failed;
        }
        if row.outcome == Outcome::Interrupted {
            // The payload may still be running, so this holds the job even
            // after an earlier failure.
            first_failure = Some((Outcome::Interrupted, None));
            break;
        }
        if row.failed() {
            first_failure.get_or_insert((row.outcome, row.exit_code));
            if step.on_failure == OnFailure::Stop || row.outcome == Outcome::TimedOut {
                break;
            }
        }
        if during.is_err() {
            first_failure.get_or_insert((Outcome::Failed, None));
            break;
        }
    }
    (r.process_outcome, r.exit_code) = first_failure.unwrap_or((Outcome::Exited, Some(0)));
    let at = clock();
    // Only the live launcher can attest that it never spawned a payload.
    // An abandoned running receipt must never acquire this timestamp here.
    if r.process_outcome == Outcome::Interrupted && r.no_step_started() {
        r.finished_at = Some(at);
    }
    finish(r, publish, during, at)
}

// Every test here needs a workspace.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;

    fn interrupt_jobs() -> Result<Jobs> {
        Ok(toml::from_str(
            r#"schema = 2
[[jobs]]
id = "pipeline"
title = "Synthetic"
logs = { dir = "logs" }
schedule = { hour = 0, minute = 0 }
[[jobs.steps]]
id = "first"
onFailure = "continue"
program = { command = "/bin/sh", args = ["-c", "echo ran >> calls"] }
skipUnchanged = { paths = ["input"] }
[[jobs.steps]]
id = "later"
program = { command = "/usr/bin/true" }
"#,
        )?)
    }

    #[cfg(unix)]
    #[test]
    fn interrupt_before_spawn_does_not_hold_the_job() -> Result<()> {
        use std::{cell::Cell, env, os::unix::process::ExitStatusExt, process::Command};

        struct Simulated;
        impl Renderer for Simulated {
            fn render(&self, _: &Path, job: Option<&Job>) -> Result<Unit> {
                let id = job.map_or("guard", |j| &j.id);
                Unit::replacement(id, format!("test-{id}"), "fixture".into(), job)
            }
        }

        // Isolate the real signal handler and its final re-raise from the
        // test harness. Synchronize at the guard clock or pre-spawn write.
        const MODE: &str = "AJOB_TEST_STOP_BEFORE_SPAWN";
        if let Ok(mode) = env::var(MODE) {
            let root = env::current_dir()?;
            let (job, r, _) =
                Workspace::lock(&root)?.admit(&Simulated, "pipeline", Source::Manual)?;
            let reads = Cell::new(0);
            let clock = || {
                reads.set(reads.get() + 1);
                if mode == "fingerprint" && reads.get() == 2 {
                    // Guard::check reads the clock just before fingerprint's
                    // first cancellation check. No sleep or large input needed.
                    // SAFETY: the signal targets only this isolated process.
                    unsafe { libc::raise(libc::SIGTERM) };
                }
                100
            };
            child::with_termination("test", true, || {
                run_steps(
                    &root,
                    &job,
                    job.steps.as_deref().unwrap(),
                    r,
                    |row| {
                        Workspace::lock(&root)?.publish("pipeline", row)?;
                        let at_first =
                            mode == "published" && row.steps[0].outcome == Outcome::Running;
                        let at_second =
                            mode.starts_with("after-") && row.steps[1].outcome == Outcome::Running;
                        if (at_first || at_second) && row.child.is_none() {
                            // SAFETY: the signal targets only this isolated process.
                            unsafe { libc::raise(libc::SIGTERM) };
                        }
                        Ok(())
                    },
                    clock,
                )
            })?;
            anyhow::bail!("expected SIGTERM");
        }

        for mode in [
            "fingerprint",
            "published",
            "after-skip",
            "after-cooldown",
            "after-spawn-error",
        ] {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            fs::create_dir(root.join(".ajob"))?;
            fs::write(root.join(SCHEDULER), r#"{"units":[]}"#)?;
            fs::write(root.join("input"), "pending")?;
            let mut jobs = interrupt_jobs()?;
            let lock = Workspace::lock(root)?;
            let first = &mut jobs.jobs[0].steps.as_mut().unwrap()[0];
            if mode == "after-cooldown" {
                first.cooldown = Some(Cooldown {
                    exit_codes: vec![42],
                    seconds: 60,
                });
                let file = format!(".ajob/step-{}.json", digest(&("pipeline", &first.id))?);
                lock.save(
                    &file,
                    &Guard {
                        cooldown_until: Some(160),
                        fingerprint: None,
                        step: None,
                    },
                )?;
            } else if mode == "after-spawn-error" {
                first.program.command = "missing".into();
            }
            fs::write(root.join(JOBS), toml::to_string(&jobs)?)?;
            let plan = lock.change(&Simulated, crate::Action::Install, &[], None, false)?;
            lock.change(
                &Simulated,
                crate::Action::Install,
                &[],
                Some(&plan.fingerprint),
                false,
            )?;
            drop(lock);
            if mode == "after-skip" {
                assert!(execute(root, &Simulated, "pipeline", Source::Manual)?.ok());
                fs::rename(root.join("logs"), root.join("first-logs"))?;
                fs::rename(root.join("calls"), root.join("first-calls"))?;
            }
            let status = Command::new(env::current_exe()?)
                .args([
                    "--exact",
                    "runner::steps::tests::interrupt_before_spawn_does_not_hold_the_job",
                    "--test-threads=1",
                ])
                .current_dir(root)
                .env(MODE, mode)
                .status()?;
            assert_eq!(status.signal(), Some(libc::SIGTERM), "{mode}");
            let ledger = Workspace::lock(root)?.ledger()?;
            let row = ledger.rows("pipeline").last().unwrap();
            // The first failure still determines the run outcome, even if a
            // later pre-spawn signal terminates the launcher.
            let expected = match mode {
                "after-cooldown" => Outcome::CoolingDown,
                "after-spawn-error" => Outcome::Failed,
                _ => Outcome::Interrupted,
            };
            assert!(row.process_outcome == expected, "{mode}");
            assert!(row.child.is_none() && !root.join("calls").exists());
            assert!(row.steps.iter().all(|s| s.started_at.is_none()));
            assert!(!root.join("logs/later.log").exists());
            assert_eq!(row.finished_at, Some(100), "{mode}");
            match mode {
                "after-skip" => {
                    assert!(row.steps[0].outcome == Outcome::SkippedUnchanged);
                    fs::write(root.join("input"), "changed")?;
                }
                "after-cooldown" => {
                    assert!(row.steps[0].outcome == Outcome::CoolingDown);
                    assert_eq!(row.steps[0].cooldown_until, Some(160));
                }
                "after-spawn-error" => {
                    assert!(row.steps[0].outcome == Outcome::Failed);
                    std::os::unix::fs::symlink("/bin/sh", root.join("missing"))?;
                }
                _ => assert!(!root.join("logs").exists()),
            }
            let unstarted = &row.steps[usize::from(mode.starts_with("after-"))..];
            assert!(unstarted.iter().all(|s| s.outcome == Outcome::NotStarted
                && s.started_at.is_none()
                && s.finished_at.is_none()));
            assert!(
                row.settled() && !row.blocks_change() && row.missing_child_guidance().is_none()
            );
            // A lost writer in the pre-spawn publication window and an
            // actual launch without native child identity must both hold.
            let mut lost = row.clone();
            lost.process_outcome = Outcome::Running;
            lost.steps[0].outcome = Outcome::Running;
            lost.finished_at = None;
            lost.ledger_recorded = false;
            lost.reconcile_owner();
            assert!(lost.blocks_change() && lost.finished_at.is_none());
            let mut launched = row.clone();
            launched.process_outcome = Outcome::Interrupted;
            launched.steps[0].started_at = Some(100);
            launched.steps[0].outcome = Outcome::Interrupted;
            assert!(launched.blocks_change() && !launched.settled());
            assert!(launched.missing_child_guidance().is_some());
            assert!(execute(root, &Simulated, "pipeline", Source::Manual)?.ok());
            assert_eq!(fs::read_to_string(root.join("calls"))?, "ran\n");
        }
        Ok(())
    }

    #[test]
    fn interrupted_receipts_use_launch_evidence_across_all_no_spawn_outcomes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let job = interrupt_jobs()?.jobs.remove(0);
        let lock = Workspace::lock(tmp.path())?;
        for outcome in [
            Outcome::NotStarted,
            Outcome::SkippedUnchanged,
            Outcome::CoolingDown,
            Outcome::Failed,
        ] {
            let mut row = Receipt::new(&job, Source::Manual)?;
            row.started_at = Some(100);
            row.finished_at = Some(101);
            row.process_outcome = Outcome::Interrupted;
            row.ledger_recorded = true;
            row.steps[0].outcome = outcome;
            if outcome != Outcome::NotStarted {
                row.steps[0].finished_at = Some(100);
            }
            lock.save(
                LEDGER,
                &Ledger(BTreeMap::from([(job.id.clone(), vec![row])])),
            )?;
            let ledger = lock.ledger()?;
            let mut next = Receipt::new(&job, Source::Manual)?;
            lock.check_admission(&job, ledger.rows(&job.id), &mut next)?;
            assert!(
                next.process_outcome == Outcome::Admitted,
                "{}",
                serde_json::to_string(&outcome)?
            );
            assert!(!ledger.interrupted(&job.id));

            // The same failure after spawn requires proof of child exit.
            let mut started = ledger.rows(&job.id)[0].clone();
            started.steps[0].started_at = Some(100);
            started.steps[0].outcome = Outcome::Failed;
            assert!(started.blocks_change() && !started.settled());
        }
        Ok(())
    }

    #[test]
    fn unsuccessful_spawn_preserves_the_last_child_including_publish_errors() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let job: Job = toml::from_str(
            r#"
id = "pipeline"
title = "Synthetic"
logs = { dir = "logs" }
schedule = { hour = 0, minute = 0 }
[[steps]]
id = "first"
program = { command = "/bin/sleep", args = ["0.1"] }
[[steps]]
id = "missing"
onFailure = "continue"
program = { command = "missing" }
[[steps]]
id = "later"
program = { command = "/usr/bin/true" }
"#,
        )?;
        let steps = job.steps.as_deref().unwrap();
        let run = Run {
            root,
            job: &job,
            start: Instant::now(),
            limit: Duration::MAX,
            clock: &|| 100,
        };
        let mut initial = Receipt::new(&job, Source::Manual)?;
        run.step(&steps[0], 0, &mut initial, &mut |_| Ok(()))?;
        assert!(initial.child.is_some() && initial.steps[0].exit_code == Some(0));
        for publish_error in [false, true] {
            let mut r = initial.clone();
            let result = run.step(&steps[1], 1, &mut r, &mut |gap| {
                assert!(gap.child.is_none());
                ensure!(!publish_error, "synthetic publication failure");
                Ok(())
            });
            assert_eq!(result.is_err(), publish_error);
            assert!(r.child == initial.child, "publish error: {publish_error}");
            assert!(r.steps[1].started_at.is_none());
            if !publish_error {
                assert!(r.steps[1].outcome == Outcome::Failed);
            }
            // Reconcile an interruption before the third launch, after
            // the owner is known gone. Missing identity must still block.
            r.owner.as_mut().unwrap().start = "1:0".into();
            r.process_outcome = Outcome::Interrupted;
            r.started_at = Some(100);
            let mut unknown = r.clone();
            unknown.child = None;
            unknown.reconcile_owner();
            assert!(unknown.blocks_change());
            r.reconcile_owner();
            assert!(!r.blocks_change() && r.finished_at.is_some());
        }
        Ok(())
    }

    #[test]
    fn cooldown_obeys_failure_policy_and_expires_at_the_recorded_second() -> Result<()> {
        for policy in ["stop", "continue"] {
            let temp = tempfile::tempdir()?;
            let root = temp.path().canonicalize()?;
            let job: Job = toml::from_str(&format!(
                r#"
id = "pipeline"
title = "Synthetic"
logs = {{ dir = "logs" }}
schedule = {{ hour = 0, minute = 0 }}
[[steps]]
id = "work"
onFailure = "{policy}"
program = {{ command = "/bin/sh", args = ["-c", "echo ran >> calls; read code < code; exit $code"] }}
cooldown = {{ exitCodes = [42], seconds = 60 }}
skipUnchanged = {{ paths = ["input"] }}
[[steps]]
id = "after"
program = {{ command = "/bin/sh", args = ["-c", "echo after >> after"] }}
"#
            ))?;
            fs::write(root.join("input"), "pending")?;
            let fire = |at, code: u8, count: usize| -> Result<Receipt> {
                fs::write(root.join("code"), format!("{code}\n"))?;
                let row = run_steps(
                    &root,
                    &job,
                    job.steps.as_deref().unwrap(),
                    Receipt::new(&job, Source::Manual)?,
                    |_| Ok(()),
                    || at,
                )?;
                assert_eq!(
                    fs::read_to_string(root.join("calls"))?,
                    "ran\n".repeat(count)
                );
                Ok(row)
            };
            let failed = fire(100, 42, 1)?;
            assert_eq!(failed.steps[0].started_at, Some(100));
            assert_eq!(failed.steps[0].finished_at, Some(100));
            assert_eq!(failed.steps[0].cooldown_until, Some(160));
            assert_eq!(failed.exit_code, Some(42));
            for at in [101, 159] {
                let held = fire(at, 0, 1)?;
                assert!(held.process_outcome == Outcome::CoolingDown && !held.ok());
                assert!(held.steps[0].outcome == Outcome::CoolingDown);
                assert_eq!(held.steps[0].started_at, None);
                assert_eq!(held.steps[0].cooldown_until, Some(160));
                assert_eq!(held.steps[1].exit_code, (policy == "continue").then_some(0));
            }
            let unlisted = fire(160, 7, 2)?;
            assert_eq!(unlisted.exit_code, Some(7));
            assert_eq!(unlisted.steps[0].cooldown_until, None);
            assert!(fire(161, 0, 3)?.ok());
            let quiet = fire(162, 0, 3)?;
            assert!(quiet.steps[0].outcome == Outcome::SkippedUnchanged && quiet.ok());
            assert_eq!(
                fs::read_to_string(root.join("after"))?,
                "after\n".repeat(if policy == "continue" { 6 } else { 2 })
            );
        }
        Ok(())
    }

    #[test]
    fn guard_state_is_keyed_by_step_id_and_fingerprint_by_declaration() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        fs::write(root.join("input"), "pending")?;
        // `variant` is passed as $0, so it edits args without changing behavior.
        let job = |timeout: u64, variant: &str, cooldown: Option<u64>, skip: bool| -> Result<Job> {
            let cooldown = cooldown
                .map(|s| format!("cooldown = {{ exitCodes = [42], seconds = {s} }}\n"))
                .unwrap_or_default();
            let skip = if skip {
                "skipUnchanged = { paths = [\"input\"] }\n"
            } else {
                ""
            };
            Ok(toml::from_str(&format!(
                r#"
id = "pipeline"
title = "Synthetic"
logs = {{ dir = "logs" }}
schedule = {{ hour = 0, minute = 0 }}
[[steps]]
id = "work"
timeoutSeconds = {timeout}
program = {{ command = "/bin/sh", args = ["-c", "echo ran >> calls; read code < code; exit $code", "{variant}"] }}
{cooldown}{skip}"#
            ))?)
        };
        let fire = |job: &Job, at, code: u8, count: usize| -> Result<Receipt> {
            fs::write(root.join("code"), format!("{code}\n"))?;
            let row = run_steps(
                &root,
                job,
                job.steps.as_deref().unwrap(),
                Receipt::new(job, Source::Manual)?,
                |_| Ok(()),
                || at,
            )?;
            assert_eq!(
                fs::read_to_string(root.join("calls"))?,
                "ran\n".repeat(count)
            );
            Ok(row)
        };
        let base = job(30, "a", Some(60), true)?;
        // AC1: a cooldown survives edits to timeoutSeconds, args and cooldown.seconds.
        assert_eq!(fire(&base, 100, 42, 1)?.steps[0].cooldown_until, Some(160));
        for (at, edited) in [
            (110, job(31, "a", Some(60), true)?),
            (120, job(30, "b", Some(60), true)?),
            (159, job(30, "a", Some(5), true)?),
        ] {
            let held = fire(&edited, at, 0, 1)?;
            assert!(held.steps[0].outcome == Outcome::CoolingDown);
            assert_eq!(held.steps[0].cooldown_until, Some(160));
        }
        assert!(fire(&job(30, "a", Some(5), true)?, 160, 0, 2)?.ok());
        // AC2: with unchanged inputs, an edit forces one run, then skips.
        let skipped = fire(&job(30, "a", Some(5), true)?, 161, 0, 2)?;
        assert!(skipped.steps[0].outcome == Outcome::SkippedUnchanged);
        assert!(fire(&base, 162, 0, 3)?.ok());
        let skipped = fire(&base, 163, 0, 3)?;
        assert!(skipped.steps[0].outcome == Outcome::SkippedUnchanged);
        // AC3: removing `cooldown` lifts an active one, with and without skipUnchanged.
        fs::write(root.join("input"), "changed")?;
        assert_eq!(fire(&base, 200, 42, 4)?.steps[0].cooldown_until, Some(260));
        assert!(fire(&job(30, "a", None, true)?, 201, 0, 5)?.ok());
        let base = job(30, "c", Some(60), false)?;
        assert_eq!(fire(&base, 210, 42, 6)?.steps[0].cooldown_until, Some(270));
        assert!(fire(&base, 211, 0, 6)?.steps[0].outcome == Outcome::CoolingDown);
        assert!(fire(&job(30, "c", None, false)?, 212, 0, 7)?.ok());
        // AC5 and AC6: an unguarded run resets existing state, so a removed
        // cooldown does not revive and a restored skipUnchanged does not reuse
        // an old fingerprint.
        assert_eq!(fire(&base, 220, 42, 8)?.steps[0].cooldown_until, Some(280));
        assert!(!fire(&job(30, "c", None, false)?, 221, 7, 9)?.ok());
        assert!(fire(&base, 222, 0, 10)?.ok());
        let skip = job(30, "d", None, true)?;
        assert!(fire(&skip, 230, 0, 11)?.ok());
        assert!(!fire(&job(30, "d", None, false)?, 231, 7, 12)?.ok());
        let rerun = fire(&skip, 232, 0, 13)?;
        assert!(rerun.steps[0].outcome == Outcome::Exited);
        let quiet = fire(&skip, 233, 0, 13)?;
        assert!(quiet.steps[0].outcome == Outcome::SkippedUnchanged);
        // A step that never had a guard gets no state file.
        let mut plain = job(30, "e", None, false)?;
        plain.steps.as_mut().unwrap()[0].id = "plain".into();
        assert!(fire(&plain, 240, 0, 14)?.ok());
        let file = format!(".ajob/step-{}.json", digest(&("pipeline", "plain"))?);
        assert!(!root.join(file).exists());
        Ok(())
    }

    // Runs `step` once in `root` at a fixed clock. Returns the run result and
    // the last receipt published, which exists even when the run fails.
    #[cfg(unix)]
    fn fire_guarded(root: &Path, guards: &str, code: u8, at: u64) -> (Result<Receipt>, Receipt) {
        fire_guarded_with(root, guards, code, at, |_| Ok(()))
    }

    fn fire_guarded_with(
        root: &Path,
        guards: &str,
        code: u8,
        at: u64,
        mut publish: impl FnMut(&Receipt) -> Result<()>,
    ) -> (Result<Receipt>, Receipt) {
        let job: Job = toml::from_str(&format!(
            r#"
id = "pipeline"
title = "Synthetic"
logs = {{ dir = "logs" }}
schedule = {{ hour = 0, minute = 0 }}
[[steps]]
id = "work"
program = {{ command = "/bin/sh", args = ["-c", "echo ran >> calls; sh payload; read code < code; exit $code"] }}
{guards}"#
        ))
        .unwrap();
        fs::write(root.join("code"), format!("{code}\n")).unwrap();
        let mut last = None;
        let result = run_steps(
            root,
            &job,
            job.steps.as_deref().unwrap(),
            Receipt::new(&job, Source::Manual).unwrap(),
            |row| {
                last = Some(row.clone());
                publish(row)
            },
            || at,
        );
        (result, last.unwrap())
    }

    #[cfg(unix)]
    fn calls(root: &Path) -> usize {
        fs::read_to_string(root.join("calls")).map_or(0, |s| s.lines().count())
    }

    #[cfg(unix)]
    fn writable(root: &Path, yes: bool) {
        use std::os::unix::fs::PermissionsExt;
        let mode = if yes { 0o755 } else { 0o555 };
        fs::set_permissions(root.join(".ajob"), fs::Permissions::from_mode(mode)).unwrap();
    }

    const SKIP: &str = "skipUnchanged = { paths = [\"input\"] }\n";
    const COOL: &str = "cooldown = { exitCodes = [42], seconds = 60 }\n";
    // The payload makes `.ajob` read-only, so the state write after the run fails.
    const BREAK_STATE: &str = "chmod a-w .ajob\n";

    #[cfg(unix)]
    fn workspace() -> Result<(tempfile::TempDir, std::path::PathBuf, String)> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        fs::create_dir(root.join(".ajob"))?;
        fs::write(root.join("input"), "pending")?;
        fs::write(root.join("payload"), "")?;
        let file = format!(".ajob/step-{}.json", digest(&("pipeline", "work"))?);
        Ok((temp, root, file))
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_step_state_stops_the_step_before_launch() -> Result<()> {
        // AC1: a dangling link and a directory at the state path.
        for broken in ["link", "dir"] {
            let (_temp, root, file) = workspace()?;
            let path = root.join(&file);
            if broken == "link" {
                std::os::unix::fs::symlink(root.join("missing"), &path)?;
            } else {
                fs::create_dir(&path)?;
            }
            let (result, row) = fire_guarded(&root, "", 0, 100);
            let error = format!("{:#}", result.err().expect(broken));
            assert!(error.contains(&file), "{broken}: {error}");
            let receipt = format!("see receipt {}: ", row.run_id);
            assert!(error.contains(&receipt), "{broken}: {error}");
            assert!(row.steps[0].outcome == Outcome::Failed, "{broken}");
            assert_eq!(calls(&root), 0, "{broken}");
            if broken == "link" {
                fs::remove_file(&path)?;
            } else {
                fs::remove_dir(&path)?;
            }
            assert!(fire_guarded(&root, "", 0, 101).0?.ok());
            assert_eq!(calls(&root), 1);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn failed_state_write_after_the_run_leaves_no_reusable_state() -> Result<()> {
        // AC2: a fingerprint, then a launch whose write after the run fails,
        // with changed inputs or with the guard removed.
        for edit in ["inputs", "guards"] {
            let (_temp, root, _) = workspace()?;
            assert!(fire_guarded(&root, SKIP, 0, 100).0?.ok());
            assert!(
                fire_guarded(&root, SKIP, 0, 101).1.steps[0].outcome == Outcome::SkippedUnchanged
            );
            fs::write(root.join("payload"), BREAK_STATE)?;
            let guards = if edit == "inputs" {
                fs::write(root.join("input"), "changed")?;
                SKIP
            } else {
                // Without guards there is no write after the run at all;
                // only the clearing write before launch protects the state.
                ""
            };
            let (result, row) = fire_guarded(&root, guards, 1, 102);
            writable(&root, true);
            fs::write(root.join("payload"), "")?;
            assert!(row.steps[0].exit_code == Some(1), "{edit}");
            assert_eq!(result.is_err(), edit == "inputs", "{edit}");
            fs::write(root.join("input"), "pending")?;
            let (result, row) = fire_guarded(&root, SKIP, 0, 103);
            assert!(
                result?.ok() && row.steps[0].outcome == Outcome::Exited,
                "{edit}"
            );
            assert_eq!(calls(&root), 3, "{edit}");
        }
        // AC3: a cooldown, then `cooldown` removed and the write after the
        // run fails; with `cooldown` restored before the end, the step runs.
        let (_temp, root, _) = workspace()?;
        let both = format!("{COOL}{SKIP}");
        assert_eq!(
            fire_guarded(&root, &both, 42, 100).1.steps[0].cooldown_until,
            Some(160)
        );
        fs::write(root.join("payload"), BREAK_STATE)?;
        fs::write(root.join("input"), "changed")?;
        let (result, _) = fire_guarded(&root, SKIP, 1, 110);
        writable(&root, true);
        fs::write(root.join("payload"), "")?;
        assert!(result.is_err());
        let (result, row) = fire_guarded(&root, &both, 0, 120);
        assert!(result?.ok() && row.steps[0].outcome == Outcome::Exited);
        assert_eq!(calls(&root), 3);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn failed_running_receipt_and_state_write_are_both_reported() -> Result<()> {
        let (_temp, root, file) = workspace()?;
        fs::write(root.join("payload"), format!("mkdir {file}\n"))?;
        let mut published = 0;
        let (result, row) = fire_guarded_with(&root, SKIP, 0, 100, |row| {
            published += 1;
            // Only the write that stores the running child fails.
            let running = row.child.is_some() && row.finished_at.is_none();
            ensure!(!running, "synthetic publication failure");
            Ok(())
        });
        let error = format!("{:#}", result.err().unwrap());
        for cause in ["synthetic publication failure", "cannot save step state"] {
            assert!(error.contains(cause), "{error}");
        }
        assert!(row.finished_at.is_some() && row.steps[0].exit_code == Some(0));
        assert!(published >= 3, "{published}");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn failed_clearing_write_stops_the_step_before_launch() -> Result<()> {
        // AC4: the stored fingerprint cannot be cleared, so nothing launches.
        let (_temp, root, file) = workspace()?;
        assert!(fire_guarded(&root, SKIP, 0, 100).0?.ok());
        fs::write(root.join("input"), "changed")?;
        writable(&root, false);
        let (result, row) = fire_guarded(&root, SKIP, 0, 101);
        writable(&root, true);
        let error = format!("{:#}", result.err().unwrap());
        assert!(error.contains(&file), "{error}");
        assert!(row.steps[0].outcome == Outcome::Failed);
        assert_eq!(calls(&root), 1);
        // AC5: a step that never declared a guard gets no state file.
        let (_temp, root, file) = workspace()?;
        assert!(fire_guarded(&root, "", 0, 100).0?.ok());
        assert!(!root.join(file).exists());
        Ok(())
    }
}
