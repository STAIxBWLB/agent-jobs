use crate::{Workspace, digest, identity::Identity, model::*};
use anyhow::{Context, Result, ensure};
use chrono::{Datelike, Local, TimeZone};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

const HISTORY_LIMIT: usize = 100;
pub(crate) const STATE: &str = ".ajob/state.json";
pub(crate) type States = BTreeMap<String, RunState>;

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RunState {
    pub install_baseline_at: Option<u64>,
    pub last_success_at: Option<u64>,
    pub last_success_fire_at: Option<u64>,
    pub last_exit_code: Option<i32>,
    pub last_run_at: Option<u64>,
}

impl RunState {
    fn recovery_waiting(&self, at: u64, interval: u64) -> bool {
        self.last_run_at
            .is_some_and(|last| at.saturating_sub(last) < interval)
    }

    pub fn covers(&self, fire: u64) -> bool {
        self.install_baseline_at.is_some_and(|at| at >= fire)
            || matches!((self.last_success_fire_at, self.last_success_at), (Some(f),Some(t)) if t >= f && f >= fire)
    }
}

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl Schedule {
    // Select a single local fire across a DST fold and skip nonexistent times.
    fn fire(&self, epoch: u64) -> Option<u64> {
        let now = Local.timestamp_opt(epoch as i64, 0).single()?;
        (0..=14).find_map(|offset| {
            let day = now
                .date_naive()
                .checked_sub_days(chrono::Days::new(offset))?;
            if !self.days_of_week.is_empty()
                && !self
                    .days_of_week
                    .contains(&(day.weekday().num_days_from_sunday() as u8))
            {
                return None;
            }
            let time = day.and_hms_opt(self.hour.into(), self.minute.into(), 0)?;
            let fire = Local.from_local_datetime(&time).earliest()?;
            (fire <= now).then_some(fire.timestamp() as u64)
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Manual,
    Calendar,
    Recovery,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Receipt {
    pub request_id: String,
    pub run_id: String,
    pub source: Source,
    pub job_revision: String,
    pub scheduled_fire_at: Option<u64>,
    pub admitted_at: u64,
    pub started_at: Option<u64>,
    pub finished_at: Option<u64>,
    pub process_outcome: Outcome,
    pub exit_code: Option<i32>,
    pub verification_outcome: Verification,
    pub ledger_recorded: bool,
    pub coalesced_into: Option<String>,
    pub owner: Option<Identity>,
    pub child: Option<Identity>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Verification {
    NotRequested,
}

impl Receipt {
    fn new(job: &Job, source: Source) -> Result<Self> {
        let owner = Identity::read(std::process::id())
            .context("cannot establish native process identity")?;
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?;
        let admitted_at = stamp.as_secs();
        let request_id = digest(&(&owner, &job.id, stamp.as_nanos()))?;
        Ok(Self {
            run_id: digest(&("run", &request_id))?,
            request_id,
            source,
            job_revision: digest(job)?,
            scheduled_fire_at: job.schedule.fire(admitted_at),
            admitted_at,
            started_at: None,
            finished_at: None,
            process_outcome: Outcome::Admitted,
            exit_code: None,
            verification_outcome: Verification::NotRequested,
            ledger_recorded: false,
            coalesced_into: None,
            owner: Some(owner),
            child: None,
        })
    }
}

#[derive(Serialize, Deserialize, Default)]
#[serde(transparent)]
pub(crate) struct Ledger(pub BTreeMap<String, Vec<Receipt>>);

impl Ledger {
    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.0.keys()
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(self.keys().all(|id| valid_id(id)), "invalid receipt ID");
        Ok(())
    }

    pub fn rows(&self, id: &str) -> &[Receipt] {
        self.0.get(id).map_or(&[], Vec::as_slice)
    }
}

impl Workspace {
    pub(crate) fn states(&self) -> Result<States> {
        Ok(self
            .read(STATE)?
            .map(|s| serde_json::from_str(&s))
            .transpose()?
            .unwrap_or_default())
    }

    fn record(&self, id: &str, receipt: &mut Receipt) -> Result<()> {
        let mut states = self.states()?;
        let state = states.entry(id.into()).or_default();
        state.last_run_at = receipt.finished_at;
        state.last_exit_code = receipt.exit_code;
        if receipt.exit_code == Some(0) {
            state.last_success_at = receipt.finished_at;
            state.last_success_fire_at = receipt.scheduled_fire_at;
        }
        self.save(STATE, &states)?;
        receipt.ledger_recorded = true;
        Ok(())
    }
}

impl Ledger {
    // Rows are appended in admission order. Select only settled rows before
    // reconciliation, then evict them in the same write as the new admission.
    fn evictions(&self, id: &str) -> Result<Vec<usize>> {
        let rows = self.rows(id);
        let needed = rows.len().saturating_sub(HISTORY_LIMIT - 1);
        let indices: Vec<_> = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.executed() && row.ledger_recorded)
            .map(|(index, _)| index)
            .take(needed)
            .collect();
        ensure!(
            indices.len() == needed,
            "receipt history full, reconcile unfinished runs"
        );
        Ok(indices)
    }

    fn update(&mut self, id: &str, r: &Receipt) -> Result<()> {
        let row = self
            .0
            .get_mut(id)
            .and_then(|rows| rows.iter_mut().find(|row| row.run_id == r.run_id))
            .context("admitted receipt missing")?;
        *row = r.clone();
        Ok(())
    }
}

impl Workspace {
    pub(crate) fn ledger(&self) -> Result<Ledger> {
        let ledger = self
            .read(LEDGER)?
            .map(|s| {
                serde_json::from_str::<Ledger>(&s)
                    .map_err(|_| anyhow::anyhow!("invalid receipt ledger"))
            })
            .transpose()?
            .unwrap_or_default();
        ledger.validate()?;
        Ok(ledger)
    }

    fn publish(&self, id: &str, r: &mut Receipt) -> Result<()> {
        let mut ledger = self.ledger()?;
        ledger.update(id, r)?;
        self.save(LEDGER, &ledger)?;
        if r.finished_at.is_some() {
            self.record(id, r)?;
            ledger.update(id, r)?;
            self.save(LEDGER, &ledger)?;
        }
        Ok(())
    }
}

pub fn execute(root: &Path, renderer: &impl Renderer, id: &str, source: Source) -> Result<Receipt> {
    let lock = Workspace::lock(root)?;
    let root = lock.root().to_path_buf();
    let (job, mut r) = lock.admit(renderer, id, source)?;
    drop(lock);

    // Other jobs and status queries must remain available during execution.
    let result = match crate::child::spawn(&root, &job) {
        Err(err) => Err(err),
        Ok(mut child) => {
            r.child = Identity::read(child.id());
            r.started_at = Some(now());
            r.process_outcome = Outcome::Running;
            let published = Workspace::lock(&root).and_then(|lock| lock.publish(id, &mut r));
            let exit = child.wait();
            published?;
            exit
        }
    };
    match result {
        Ok(exit) => {
            r.process_outcome = Outcome::Exited;
            r.exit_code = exit.code();
        }
        Err(_) => r.process_outcome = Outcome::Failed,
    }
    r.finished_at = Some(now());
    Workspace::lock(&root)?.publish(id, &mut r)?;
    Ok(r)
}

pub struct TickResult {
    pub id: String,
    pub result: Result<Receipt>,
}

pub fn tick(root: &Path, renderer: &impl Renderer) -> Result<Vec<TickResult>> {
    let lock = Workspace::lock(root)?;
    lock.check_recovery()?;
    let state = lock.snapshot()?;
    ensure!(
        state.guard_ok(&renderer.render(lock.root(), None)?),
        "workspace guard differs, review doctor"
    );
    let states = lock.states()?;
    let at = now();
    let mut ids = Vec::new();
    for job in &state.jobs.jobs {
        if job.schedule.recovery_mode != Mode::MissedFire || state.hold(job).is_some() {
            continue;
        }
        let Some(fire) = job.schedule.fire(at) else {
            continue;
        };
        if states.get(&job.id).is_some_and(|s| {
            s.covers(fire) || s.recovery_waiting(at, job.schedule.recovery_interval_seconds)
        }) {
            continue;
        }
        ids.push(job.id.clone());
    }
    drop(lock);
    // A single job can lose the admission race after this scan. Keep the
    // result for each ID so later jobs still get their own admission check.
    Ok(ids
        .into_iter()
        .map(|id| TickResult {
            result: execute(root, renderer, &id, Source::Recovery),
            id,
        })
        .collect())
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Admitted,
    Running,
    Exited,
    Failed,
}

impl Receipt {
    pub fn ok(&self) -> bool {
        self.process_outcome == Outcome::Exited && self.exit_code == Some(0)
    }

    pub fn executed(&self) -> bool {
        self.finished_at.is_some()
            && matches!(self.process_outcome, Outcome::Exited | Outcome::Failed)
    }
}

impl Ledger {
    pub fn interrupted(&self, id: &str) -> bool {
        self.rows(id)
            .iter()
            .any(|r| !r.executed() || !r.ledger_recorded)
    }
}

impl Workspace {
    fn admit(&self, renderer: &impl Renderer, id: &str, source: Source) -> Result<(Job, Receipt)> {
        self.check_recovery()?;
        let mut state = self.snapshot()?;
        let job = state.jobs.get(id).context("unknown job")?.clone();
        ensure!(
            state.hold(&job).is_none(),
            "job disabled or held for review"
        );
        ensure!(
            state.scheduler.for_id(id) == [&renderer.render(self.root(), Some(&job))?]
                && state.guard_ok(&renderer.render(self.root(), None)?),
            "unit drift, review doctor"
        );
        let r = Receipt::new(&job, source)?;
        let evictions = state.ledger.evictions(id)?;
        let rows = state.ledger.0.entry(id.into()).or_default();
        let mut reconciled = false;
        for prior in rows.iter_mut() {
            if prior.executed() && !prior.ledger_recorded {
                self.record(id, prior)?;
                reconciled = true;
            }
        }
        if reconciled {
            self.save(LEDGER, &state.ledger)?;
        }
        ensure!(!state.ledger.interrupted(id), "active or interrupted job");
        if source == Source::Recovery {
            ensure!(
                job.schedule.recovery_mode == Mode::MissedFire,
                "job no longer uses missedFire"
            );
        }
        if source != Source::Manual && job.schedule.recovery_mode == Mode::MissedFire {
            let fire = r.scheduled_fire_at.context("no scheduled fire")?;
            if let Some(previous) = self.states()?.get(id) {
                ensure!(!previous.covers(fire), "fire already covered");
                // Another invocation may have finished since tick's snapshot.
                ensure!(
                    source != Source::Recovery
                        || !previous.recovery_waiting(
                            r.admitted_at,
                            job.schedule.recovery_interval_seconds
                        ),
                    "recovery interval has not elapsed"
                );
            }
        }
        let rows = state.ledger.0.entry(id.into()).or_default();
        for index in evictions.into_iter().rev() {
            rows.remove(index);
        }
        rows.push(r.clone());
        self.save(LEDGER, &state.ledger)?;
        Ok((job, r))
    }
}

#[cfg(test)]
mod tests {
    use super::RunState;

    #[test]
    fn recovery_interval_includes_the_deadline_and_handles_clock_rollback() {
        let state = RunState {
            last_run_at: Some(100),
            ..RunState::default()
        };
        assert!(state.recovery_waiting(99, 3600));
        assert!(state.recovery_waiting(3699, 3600));
        assert!(!state.recovery_waiting(3700, 3600));
    }
}
