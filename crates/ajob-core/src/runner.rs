mod admission;
pub(crate) mod inputs;
mod steps;
use crate::{Workspace, digest, identity::Identity, model::*};
pub use admission::supervise;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
pub use steps::StepReceipt;

pub(crate) const HISTORY_LIMIT: usize = 100;
pub(crate) const STATE: &str = ".ajob/state.json";
pub(crate) type States = BTreeMap<String, RunState>;

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RunState {
    pub install_baseline_at: Option<u64>,
    pub last_success_at: Option<u64>,
    pub last_success_fire_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_deferred_fire_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_step_fire_at: Option<u64>,
    /// A run here has said whether the job works since the last import, so a
    /// success of the legacy owner is older whatever its time.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub decided_since_import: bool,
    pub last_exit_code: Option<i32>,
    pub last_run_at: Option<u64>,
}

impl RunState {
    // Rollback can leave newer execution evidence in either workspace ledger.
    // Keep each fire paired with its own completion, even across long runs.
    pub(crate) fn merge_legacy(&mut self, legacy: Self) {
        let success = |s: &Self| {
            let covered = s
                .last_success_fire_at
                .filter(|fire| s.last_success_at.is_some_and(|at| at >= *fire));
            (covered, s.last_success_at)
        };
        self.decided_since_import = false;
        if success(&legacy) > success(self) {
            self.last_success_at = legacy.last_success_at;
            self.last_success_fire_at = legacy.last_success_fire_at;
        }
        self.install_baseline_at = self.install_baseline_at.max(legacy.install_baseline_at);
        if legacy.last_run_at > self.last_run_at {
            self.last_run_at = legacy.last_run_at;
            self.last_exit_code = legacy.last_exit_code;
        }
    }

    fn recovery_waiting(&self, at: u64, interval: u64) -> bool {
        self.last_run_at
            .is_some_and(|last| at.saturating_sub(last) < interval)
    }

    /// When the guard may run this fire, if it still has to.
    pub(crate) fn recovery_due(&self, job: &Job, fire: u64) -> Option<u64> {
        let settled = self.covers(fire)
            || self.last_deferred_fire_at == Some(fire)
            || (job.steps.is_some() && self.last_step_fire_at == Some(fire));
        let interval = job.schedule.recovery_interval_seconds;
        let last = self.last_run_at.filter(|_| interval > 0);
        (!settled).then(|| last.map_or(0, |last| last.saturating_add(interval)))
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
    pub verification_outcome: String,
    #[serde(default)]
    pub ledger_recorded: bool,
    pub coalesced_into: Option<String>,
    pub owner: Option<Identity>,
    pub child: Option<Identity>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<StepReceipt>,
    // Transient CLI guidance, never part of the persisted receipt.
    #[serde(skip)]
    pub guidance: Option<&'static str>,
}

impl Receipt {
    pub(crate) fn new(job: &Job, source: Source) -> Result<Self> {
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
            verification_outcome: "notRequested".into(),
            ledger_recorded: false,
            coalesced_into: None,
            owner: Some(owner),
            child: None,
            steps: job.steps.iter().flatten().map(StepReceipt::new).collect(),
            guidance: None,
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
        if receipt.process_outcome == Outcome::Deferred && receipt.source != Source::Manual {
            state.last_deferred_fire_at = receipt.scheduled_fire_at;
        }
        // A failed scheduled pipeline consumes the fire too. Do not turn
        // missed-fire recovery into a retry, or report failure as success.
        if !receipt.steps.is_empty() && receipt.source != Source::Manual {
            state.last_step_fire_at = receipt.scheduled_fire_at;
        }
        state.decided_since_import |= receipt.decides();
        state.last_run_at = receipt.finished_at;
        // Maru records a signal exit as -1 in state. The receipt keeps the
        // native exit code absent, including when reconciling a lost write.
        state.last_exit_code = match (receipt.process_outcome, receipt.exit_code) {
            (Outcome::Exited | Outcome::TimedOut, None) => Some(-1),
            (_, code) => code,
        };
        if receipt.exit_code == Some(0) {
            state.last_success_at = receipt.finished_at;
            state.last_success_fire_at = receipt.scheduled_fire_at;
        }
        // The rollback evidence is durable before the state, and both before
        // the settled marker, so an unsettled receipt cannot be evicted.
        self.record_evidence(id, receipt)?;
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
        // Repeated skips must not displace the last execution evidence, nor
        // attempts that launched nothing the run that still decides `jobs`.
        // ponytail: that run still goes when every other row is unresolved.
        // Copy it to the state if a job may keep that many interruptions.
        let deciding = rows.iter().rposition(Receipt::decides);
        let mut indices: Vec<_> = (0..rows.len()).filter(|&i| rows[i].settled()).collect();
        indices.sort_by_key(|&i| (Some(i) == deciding, rows[i].executed()));
        indices.truncate(needed);
        // The caller removes by descending index, independent of priority.
        indices.sort_unstable();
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

    /// The latest `limit` receipts of a job, newest first. A run whose owner is
    /// gone reads as interrupted, but its finish time stays unknown.
    pub fn receipts(&self, id: &str, limit: usize) -> Result<Vec<Receipt>> {
        let state = self.snapshot()?;
        ensure!(state.ids().contains(id), "unknown job");
        let rows = state.ledger.rows(id).iter().rev().take(limit);
        Ok(rows
            .map(|row| {
                let mut copy = row.clone();
                copy.reconcile_owner();
                copy.finished_at = row.finished_at;
                copy
            })
            .collect())
    }

    fn publish(&self, id: &str, r: &mut Receipt) -> Result<()> {
        let mut ledger = self.ledger()?;
        ledger.update(id, r)?;
        self.save(LEDGER, &ledger)?;
        if r.finished_at.is_some() {
            self.record(id, r)?;
            ledger.update(id, r)?;
            if r.ok() {
                settle_interruptions(ledger.0.get_mut(id).unwrap());
            }
            self.save(LEDGER, &ledger)?;
        }
        Ok(())
    }
}

pub fn execute(root: &Path, renderer: &impl Renderer, id: &str, source: Source) -> Result<Receipt> {
    let lock = Workspace::lock(root)?;
    let root = lock.root().to_path_buf();
    let (job, r, ticket) = lock.admit(renderer, id, source)?;
    drop(lock);
    if r.process_outcome != Outcome::Admitted {
        return Ok(r);
    }

    let timed = job.needs_supervision();
    crate::child::with_termination(id, timed, || {
        if let Some(ticket) = ticket {
            return admission::launch(&root, id, r, ticket, timed);
        }
        run_admitted(&root, &job, r, |receipt| {
            Workspace::lock(&root)?.publish(id, receipt)
        })
    })
}

fn run_admitted(
    root: &Path,
    job: &Job,
    mut r: Receipt,
    mut publish: impl FnMut(&mut Receipt) -> Result<()>,
) -> Result<Receipt> {
    if let Some(steps) = &job.steps {
        return steps::run_steps(root, job, steps, r, publish, now);
    }
    let program = job.program.as_ref().context("missing program")?;
    // Other jobs and status queries must remain available during execution.
    let mut running = Ok(());
    let result = match crate::child::spawn(root, job, program, None) {
        Err(err) => Err(err),
        Ok(child) => {
            r.child = Identity::read(child.id());
            r.started_at = Some(now());
            r.process_outcome = Outcome::Running;
            if let Some(seconds) = job.timeout_seconds {
                let (write, exit) = wait_while_publishing(&mut r, &mut publish, || {
                    crate::child::wait(child, Some(Duration::from_secs(seconds)))
                });
                running = write;
                exit
            } else {
                running = publish(&mut r).context("cannot publish running receipt");
                crate::child::wait(child, None)
            }
        }
    };
    let (exit, stopped) = crate::child::recorded(result);
    (r.process_outcome, r.exit_code) = exit;
    finish(r, publish, both(running, stopped), now())
}

// A concurrent workspace operation can delay receipt publication. The
// deadline and signal handler must still run while we wait for the lock.
fn wait_while_publishing<T: Send>(
    receipt: &mut Receipt,
    publish: &mut impl FnMut(&mut Receipt) -> Result<()>,
    wait: impl FnOnce() -> T + Send,
) -> (Result<()>, T) {
    std::thread::scope(|scope| {
        let (start, started) = std::sync::mpsc::channel::<()>();
        let waiter = scope.spawn(move || {
            let _ = started.recv();
            wait()
        });
        // From here on only the waiter takes the signals that stop the run.
        #[cfg(unix)]
        let _signals = crate::child::SignalsToWaiter::new();
        drop(start);
        let write = publish(receipt).context("cannot publish running receipt");
        (write, waiter.join().expect("child waiter panicked"))
    })
}

fn finish(
    mut r: Receipt,
    mut publish: impl FnMut(&mut Receipt) -> Result<()>,
    during: Result<()>,
    at: u64,
) -> Result<Receipt> {
    // A spawned child still requires reconciliation after both owners are gone.
    if r.process_outcome != Outcome::Interrupted {
        r.finished_at = Some(at);
    }
    // A transient running-write failure must not discard a known exit.
    let terminal = publish(&mut r).context("cannot publish terminal receipt");
    let id = &r.run_id;
    match (during, terminal) {
        (Ok(()), Ok(())) => Ok(r),
        (Err(error), Ok(())) => Err(error.context(format!(
            "an error occurred during the run, see receipt {id}"
        ))),
        // The admitted receipt is stored in any case.
        (during, terminal) => both(during, terminal).context(unstored(id)).map(|()| r),
    }
}

fn unstored(id: &str) -> String {
    format!("the result may not be fully stored, see receipt {id}")
}

/// Keep both causes when two actions fail.
fn both(first: Result<()>, second: Result<()>) -> Result<()> {
    match (first, second) {
        (Err(first), Err(second)) => Err(anyhow::anyhow!("{first:#}. {second:#}")),
        (first, second) => first.and(second),
    }
}

/// Run the due jobs in turn. `report` gets each result before the next job
/// starts, because a signal during a job ends the process.
pub fn tick(
    root: &Path,
    renderer: &impl Renderer,
    mut report: impl FnMut(&str, Result<Receipt>),
) -> Result<()> {
    let lock = Workspace::lock(root)?;
    lock.check_recovery()?;
    let state = lock.snapshot()?;
    state.scheduler.check_mode(renderer)?;
    ensure!(
        state.registration(renderer, lock.root(), None)?.works(),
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
        if states
            .get(&job.id)
            .is_some_and(|s| s.recovery_due(job, fire).is_none_or(|due| due > at))
        {
            continue;
        }
        ids.push(job.id.clone());
    }
    drop(lock);
    // A single job can lose the admission race after this scan. Report the
    // result for each ID so later jobs still get their own admission check.
    for id in ids {
        let result =
            execute(root, renderer, &id, Source::Recovery).and_then(|receipt| {
                match receipt.process_outcome {
                    Outcome::Disabled => anyhow::bail!("job disabled"),
                    Outcome::Deduplicated => anyhow::bail!("fire already covered"),
                    Outcome::Interrupted | Outcome::SkippedActive => {
                        if let Some(guidance) = receipt.guidance {
                            anyhow::bail!("active or interrupted job. {guidance}");
                        }
                        anyhow::bail!("active or interrupted job")
                    }
                    _ => Ok(receipt),
                }
            });
        report(&id, result);
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Admitted,
    Running,
    Exited,
    Failed,
    Deferred,
    TimedOut,
    Interrupted,
    SkippedActive,
    Deduplicated,
    Disabled,
    NotStarted,
    SkippedUnchanged,
    CoolingDown,
}

impl Receipt {
    pub fn ok(&self) -> bool {
        self.process_outcome == Outcome::Exited && self.exit_code == Some(0)
    }

    fn skip(&mut self, outcome: Outcome, prior: Option<&Receipt>) {
        self.process_outcome = outcome;
        self.finished_at = Some(now());
        self.coalesced_into = prior.map(|r| r.run_id.clone());
        // This is a terminal decision. It never publishes an execution result.
        self.ledger_recorded = true;
    }

    /// A request that started nothing.
    pub(crate) fn suppressed(&self) -> bool {
        match self.process_outcome {
            Outcome::Deduplicated | Outcome::SkippedActive | Outcome::Disabled => true,
            Outcome::Interrupted => self.coalesced_into.is_some(),
            _ => false,
        }
    }

    // Successful spawn sets started_at even if the native identity lookup
    // failed. Step outcomes alone cannot distinguish a spawn error from a
    // failed wait, and an empty list belongs to a single-program receipt.
    fn no_step_started(&self) -> bool {
        !self.steps.is_empty() && self.steps.iter().all(|step| step.started_at.is_none())
    }

    // Only the step launcher finishes a childless interrupt. A missing
    // child on an admitted or running receipt proves nothing: reconciliation
    // cannot assign a finish time without both native identities.
    fn interrupted_before_spawn(&self) -> bool {
        self.process_outcome == Outcome::Interrupted
            && self.coalesced_into.is_none()
            && self.finished_at.is_some()
            && self.started_at.is_some()
            && self.child.is_none()
            && self.no_step_started()
    }

    /// A request that ended before any program was launched. An interruption
    /// that cannot prove this is not one.
    fn started_nothing(&self) -> bool {
        self.suppressed()
            || self.interrupted_before_spawn()
            || self.executed() && (self.started_at.is_none() || self.no_step_started())
    }

    /// Whether this run says if the job works. One that skipped every
    /// unchanged step succeeded without a start.
    pub(crate) fn decides(&self) -> bool {
        let ended = self.executed() || self.process_outcome == Outcome::Interrupted;
        self.ok() || ended && !self.started_nothing()
    }

    fn settled(&self) -> bool {
        self.finished_at.is_some()
            && self.ledger_recorded
            && match self.process_outcome {
                Outcome::Admitted | Outcome::Running => false,
                // A suppressed request points to the original interruption.
                // Only that original carries native process ownership.
                Outcome::Interrupted => {
                    self.coalesced_into.is_some()
                        || self.interrupted_before_spawn()
                        || self.confirmed_gone()
                }
                _ => true,
            }
    }

    pub(crate) fn missing_child_guidance(&self) -> Option<&'static str> {
        let may_have_spawned = matches!(
            self.process_outcome,
            Outcome::Admitted | Outcome::Running | Outcome::Interrupted
        );
        (may_have_spawned && self.child.is_none() && !self.interrupted_before_spawn()).then_some(
            concat!(
                "Missing child identity. Wait for the launcher to finish. ",
                "If the launcher exited without recording the child, ajob cannot clear this hold. ",
                "Keep the receipt and review the job logs, process list and external effects ",
                "with the workspace owner."
            ),
        )
    }

    fn confirmed_gone(&self) -> bool {
        self.owner.as_ref().is_some_and(|p| !p.possibly_live())
            && self.child.as_ref().is_some_and(|p| !p.possibly_live())
    }

    fn blocks_change(&self) -> bool {
        // A finished interruption still guards its fire and stays in history.
        // Transferring ownership only requires proof both processes are gone.
        if self.process_outcome == Outcome::Interrupted
            && self.coalesced_into.is_none()
            && !self.interrupted_before_spawn()
        {
            return self.finished_at.is_none() || !self.confirmed_gone();
        }
        !self.settled()
    }

    pub(crate) fn reconcile_owner(&mut self) {
        if matches!(self.process_outcome, Outcome::Running | Outcome::Admitted)
            && self.owner.as_ref().is_some_and(|p| !p.possibly_live())
        {
            self.process_outcome = Outcome::Interrupted;
            for step in &mut self.steps {
                if step.outcome == Outcome::Running {
                    step.outcome = Outcome::Interrupted;
                }
            }
            self.ledger_recorded = false;
        }
        if self.process_outcome == Outcome::Interrupted
            && !self.ledger_recorded
            && self.finished_at.is_none()
            && self.confirmed_gone()
        {
            self.finished_at = Some(now());
        }
    }

    pub fn executed(&self) -> bool {
        self.finished_at.is_some()
            && matches!(
                self.process_outcome,
                Outcome::Exited | Outcome::Failed | Outcome::TimedOut | Outcome::CoolingDown
            )
    }
}

impl Ledger {
    pub fn change_blocker(&self, id: &str) -> Option<&Receipt> {
        self.rows(id).iter().find(|r| r.blocks_change())
    }

    pub fn interrupted(&self, id: &str) -> bool {
        self.rows(id).iter().any(|r| !r.settled())
    }

    /// A copy in which the runs whose processes are gone have ended.
    pub fn reconciled(&self) -> Self {
        let mut rows = self.0.clone();
        for row in rows.values_mut().flatten() {
            row.reconcile_owner();
        }
        Self(rows)
    }

    /// The scheduled receipt that describes a fire, as a reconciled copy.
    /// Suppressed requests only count when nothing else describes the fire.
    pub fn scheduled(&self, id: &str, fire: u64) -> Option<Receipt> {
        let rows = || {
            self.rows(id)
                .iter()
                .rev()
                .filter(|r| r.source != Source::Manual && r.scheduled_fire_at == Some(fire))
        };
        let mut row = rows()
            .find(|r| !r.suppressed())
            .or_else(|| rows().next())?
            .clone();
        row.reconcile_owner();
        Some(row)
    }
}

impl Workspace {
    fn admit(
        &self,
        renderer: &impl Renderer,
        id: &str,
        source: Source,
    ) -> Result<(Job, Receipt, Option<admission::Ticket>)> {
        self.check_recovery()?;
        let mut state = self.snapshot()?;
        state.scheduler.check_mode(renderer)?;
        let job = state.jobs.get(id).context("unknown job")?.clone();
        let mut r = Receipt::new(&job, source)?;
        if !job.enabled || job.retired {
            r.skip(Outcome::Disabled, None);
        } else {
            if let Some(reason) = state.hold(&job) {
                anyhow::bail!("{reason}");
            }
            ensure!(
                state
                    .registration(renderer, self.root(), Some(&job))?
                    .works()
                    && state.registration(renderer, self.root(), None)?.works(),
                "unit drift, review doctor. If edited, restore the installed declaration, roll back, then edit and reinstall."
            );
        }
        let evictions = state.ledger.evictions(id)?;
        let rows = state.ledger.0.entry(id.into()).or_default();
        let mut reconciled = false;
        for prior in rows.iter_mut() {
            if (prior.executed()
                || prior.process_outcome == Outcome::Deferred
                || prior.interrupted_before_spawn())
                && prior.finished_at.is_some()
                && !prior.ledger_recorded
            {
                self.record(id, prior)?;
                reconciled = true;
            }
            prior.reconcile_owner();
        }
        if reconciled {
            settle_interruptions(rows);
            self.save(LEDGER, &state.ledger)?;
        }
        let rows = state.ledger.0.entry(id.into()).or_default();
        if r.process_outcome == Outcome::Admitted {
            self.check_admission(&job, rows, &mut r)?;
        }
        for index in evictions.into_iter().rev() {
            rows.remove(index);
        }
        let ticket = if job.heavy == Some(true) && r.process_outcome == Outcome::Admitted {
            Some(admission::issue(&mut r, &state.scheduler, id)?)
        } else {
            None
        };
        rows.push(r.clone());
        self.save(LEDGER, &state.ledger)?;
        Ok((job, r, ticket))
    }

    fn check_admission(&self, job: &Job, rows: &[Receipt], r: &mut Receipt) -> Result<()> {
        // A lost launcher cannot prove that its child exited. Unknown ownership
        // blocks even a manual request, regardless of the logical fire.
        if let Some(active) = rows.iter().find(|p| p.blocks_change()) {
            r.guidance = active.missing_child_guidance();
            r.skip(Outcome::SkippedActive, Some(active));
            return Ok(());
        }
        if r.source == Source::Manual {
            return Ok(());
        }
        if let Some(prior) = rows.iter().find(|p| {
            p.process_outcome == Outcome::Interrupted
                && p.coalesced_into.is_none()
                && !p.interrupted_before_spawn()
                && (p.scheduled_fire_at == r.scheduled_fire_at
                    || (p.scheduled_fire_at.is_none() && !p.ledger_recorded))
        }) {
            r.skip(Outcome::Interrupted, Some(prior));
            return Ok(());
        }
        if r.source == Source::Recovery {
            ensure!(
                job.schedule.recovery_mode == Mode::MissedFire,
                "job no longer uses missedFire"
            );
        }
        let missed = job.schedule.recovery_mode == Mode::MissedFire;
        // Each positive Repeat interval is a separate occurrence even when it
        // shares the previous calendar timestamp. Never retry a deferred calendar fire.
        if (missed
            || ((job.heavy == Some(true) || job.steps.is_some())
                && job.schedule.recovery_interval_seconds == 0))
            && let Some(previous) = self.states()?.get(&job.id)
        {
            let fire = r.scheduled_fire_at.context("no scheduled fire")?;
            if previous.last_deferred_fire_at == Some(fire)
                || (job.steps.is_some() && previous.last_step_fire_at == Some(fire))
                || (missed && previous.covers(fire))
            {
                r.skip(Outcome::Deduplicated, None);
            } else if r.source == Source::Recovery {
                ensure!(
                    !previous
                        .recovery_waiting(r.admitted_at, job.schedule.recovery_interval_seconds),
                    "recovery interval has not elapsed"
                );
            }
        }
        Ok(())
    }
}

// An interrupted run remains protected until a subsequent successful run
// has reached the ledger. A skipped request is never settlement evidence.
fn settle_interruptions(rows: &mut [Receipt]) {
    let Some(index) = rows.iter().rposition(|r| r.ok() && r.ledger_recorded) else {
        return;
    };
    for prior in &mut rows[..index] {
        if prior.process_outcome == Outcome::Interrupted
            && !prior.ledger_recorded
            && prior.finished_at.is_some()
            && prior.confirmed_gone()
        {
            prior.ledger_recorded = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn live_or_unknown_child_prevents_settlement_even_with_an_exit_timestamp() {
        let jobs: Jobs =
            serde_json::from_str(include_str!("../../../tests/fixtures/jobs.json")).unwrap();
        let mut r = Receipt::new(&jobs.jobs[0], Source::Calendar).unwrap();
        let live = r.owner.clone().unwrap();
        // Same PID, different creation time models a superseded launcher.
        r.owner.as_mut().unwrap().start = "1:0".into();
        r.child = Some(live);
        r.process_outcome = Outcome::Running;
        r.reconcile_owner();
        assert!(r.process_outcome == Outcome::Interrupted);
        assert!(r.finished_at.is_none());
        r.finished_at = Some(now());
        assert!(r.blocks_change());
        r.ledger_recorded = true;
        assert!(!r.settled());
        r.child.as_mut().unwrap().start.clear();
        assert!(!r.settled());
        assert!(r.blocks_change());
        r.child.as_mut().unwrap().start = "1:0".into();
        assert!(r.settled());
        assert!(!r.blocks_change());
    }

    #[cfg(unix)]
    #[test]
    fn running_write_failure_still_attempts_terminal_publication() {
        let mut jobs: Jobs =
            serde_json::from_str(include_str!("../../../tests/fixtures/jobs.json")).unwrap();
        let job = &mut jobs.jobs[0];
        job.program.as_mut().unwrap().command = "/usr/bin/true".into();
        job.program.as_mut().unwrap().args.clear();
        for (fail_running, fail_terminal) in [(true, false), (false, true), (true, true)] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let admitted = Receipt::new(job, Source::Manual).unwrap();
            let run_id = admitted.run_id.clone();
            let ledger = Ledger(BTreeMap::from([(job.id.clone(), vec![admitted.clone()])]));
            Workspace::lock(root)
                .unwrap()
                .save(LEDGER, &ledger)
                .unwrap();
            let (result, stored) = admission::track(root, job, admitted, |row| {
                if row.process_outcome == Outcome::Running {
                    anyhow::ensure!(!fail_running, "running fault");
                } else {
                    anyhow::ensure!(!fail_terminal, "terminal fault");
                }
                Workspace::lock(root)?.publish(&job.id, row)
            });
            let message = format!("{:#}", result.err().unwrap());
            assert_eq!(message.contains("running fault"), fail_running);
            assert_eq!(message.contains("terminal fault"), fail_terminal);
            assert_eq!(message.contains("may not be fully stored"), fail_terminal);
            assert_eq!(stored, !fail_terminal);
            assert!(message.contains(&format!("see receipt {run_id}: ")));
            let lock = Workspace::lock(root).unwrap();
            let stored = lock.ledger().unwrap();
            let row = &stored.rows(&job.id)[0];
            assert_eq!(row.run_id, run_id);
            if !fail_terminal {
                assert!(row.ok() && row.ledger_recorded && row.finished_at.is_some());
                assert_eq!(
                    lock.states().unwrap()[&job.id].last_success_at,
                    row.finished_at
                );
            }
        }
    }

    #[test]
    fn reimport_keeps_success_pairs_separate_from_the_last_attempt_and_baseline() {
        let mut state = RunState {
            install_baseline_at: Some(20),
            last_success_fire_at: Some(40),
            last_success_at: Some(60),
            last_run_at: Some(100),
            last_deferred_fire_at: None,
            last_step_fire_at: None,
            decided_since_import: false,
            last_exit_code: Some(1),
        };
        state.merge_legacy(RunState {
            install_baseline_at: Some(30),
            last_success_fire_at: Some(35),
            last_success_at: Some(90),
            last_run_at: Some(90),
            last_deferred_fire_at: None,
            last_step_fire_at: None,
            decided_since_import: false,
            last_exit_code: Some(0),
        });
        assert_eq!(state.last_success_fire_at, Some(40));
        assert_eq!(state.last_success_at, Some(60));
        assert_eq!(state.last_run_at, Some(100));
        assert_eq!(state.last_exit_code, Some(1));
        assert_eq!(state.install_baseline_at, Some(30));
        state.merge_legacy(RunState {
            last_success_at: Some(110),
            last_success_fire_at: Some(120),
            ..RunState::default()
        });
        assert!(state.covers(40));
        assert!(!state.covers(41));
    }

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
