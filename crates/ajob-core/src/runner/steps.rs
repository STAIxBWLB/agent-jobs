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
}

// Guard state belongs to a particular step declaration. A changed command
// cannot inherit a successful fingerprint from the command it replaced.
impl Guard {
    fn load(root: &Path, file: &str) -> Result<Self> {
        match Workspace::lock(root)?.read(file)? {
            Some(text) => serde_json::from_str(&text)
                .map_err(|_| anyhow::anyhow!("invalid step state, check {file}")),
            None => Ok(Self::default()),
        }
    }

    fn check(&self, run: &Run<'_>, step: &Step, row: &mut StepReceipt) -> Option<String> {
        let at = (run.clock)();
        if self.cooldown_until.is_some_and(|end| at < end) {
            row.outcome = Outcome::CoolingDown;
            row.cooldown_until = self.cooldown_until;
            return None;
        }
        let paths = &step.skip_unchanged.as_ref()?.paths;
        let input = inputs::fingerprint(run.root, paths, || run.stop().is_some()).ok()?;
        if self.fingerprint.as_ref() == Some(&input) {
            row.outcome = Outcome::SkippedUnchanged;
        }
        Some(input)
    }

    fn record(
        root: &Path,
        file: &str,
        step: &Step,
        row: &mut StepReceipt,
        input: Option<String>,
    ) -> Result<()> {
        let mut next = Self::default();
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
    ) -> Result<()> {
        let row = &mut r.steps[i];
        if let Some(stop) = self.stop() {
            row.outcome = stop;
            return Ok(());
        }
        let mut state = None;
        if step.cooldown.is_some() || step.skip_unchanged.is_some() {
            let file = format!(".ajob/step-{}.json", digest(&(&self.job.id, step))?);
            let guard = Guard::load(self.root, &file)?;
            let input = guard.check(self, step, row);
            if let Some(stop) = self.stop() {
                row.outcome = stop;
            }
            if row.outcome != Outcome::NotStarted {
                return Ok(());
            }
            state = Some((file, input));
        }

        // Clear the previous identity before another spawn. Losing the
        // launcher here must not prove a new, unpublished child is gone.
        r.child = None;
        row.outcome = Outcome::Running;
        publish(r).context("cannot publish step start")?;
        if let Some(stop) = self.stop() {
            r.steps[i].outcome = stop;
            return Ok(());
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
        (row.outcome, row.exit_code) = result.unwrap_or((Outcome::Failed, None));
        row.finished_at = Some((self.clock)());
        if let Some((file, input)) = state {
            Guard::record(self.root, &file, step, row, input).context("cannot save step state")?;
        }
        write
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
    let mut writes = Ok(());
    for (i, step) in steps.iter().enumerate() {
        writes = run.step(step, i, &mut r, &mut publish);
        let row = &mut r.steps[i];
        row.finished_at.get_or_insert_with(&clock);
        if writes.is_err() && matches!(row.outcome, Outcome::Running | Outcome::NotStarted) {
            row.outcome = Outcome::Failed;
        }
        if row.failed() {
            first_failure.get_or_insert((row.outcome, row.exit_code));
            if step.on_failure == OnFailure::Stop
                || matches!(row.outcome, Outcome::TimedOut | Outcome::Interrupted)
            {
                break;
            }
        }
        if writes.is_err() {
            first_failure.get_or_insert((Outcome::Failed, None));
            break;
        }
    }
    (r.process_outcome, r.exit_code) = first_failure.unwrap_or((Outcome::Exited, Some(0)));
    finish(r, publish, writes, clock())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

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
}
