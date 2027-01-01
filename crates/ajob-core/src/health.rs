use crate::{Outcome, Receipt, Renderer, Source, StepReceipt, Workspace, digest, model::*, runner};
use anyhow::{Result, ensure};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// Why `workspace` is in `drift` while a change is unfinished.
pub const UNFINISHED: &str = "unfinished change, review rollback";

#[derive(Serialize, Default)]
pub struct Report {
    pub confirmed: BTreeMap<String, &'static str>,
    pub deferred: BTreeMap<String, &'static str>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub steps: BTreeMap<String, Vec<StepReceipt>>,
    pub drift: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnosis: Option<BTreeMap<String, Diagnosis>>,
    /// `drift` files an unfinished change under `workspace`, which can also be
    /// a job ID. Only this tells the two apart. Not part of the JSON.
    #[serde(skip)]
    pub unfinished: bool,
    /// The registrations that name the executable of one Suite version, by ID.
    /// Installing without an ID moves them to the launcher.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub pinned: BTreeMap<String, String>,
    /// Another difference of a registration keeps the pinned ones from moving.
    /// Not part of the JSON.
    #[serde(skip)]
    pub move_blocked: bool,
    /// The registered guard has drifted, which rejects every install. A plan
    /// can still create a guard that is missing. Not part of the JSON.
    #[serde(skip)]
    pub guard_blocks: bool,
    /// Why an install plan excludes a job that has no registration from ajob,
    /// such as another owner. Not part of the JSON.
    #[serde(skip)]
    pub install_blocks: BTreeMap<String, &'static str>,
    /// The IDs whose `drift` reason is the text of a runtime error, which can
    /// name a local path. Not part of the JSON.
    #[serde(skip)]
    pub errors: BTreeSet<String>,
}

impl Report {
    fn pin(&mut self, id: &str, pinned: &Pinned) {
        self.pinned.insert(id.into(), pinned.version.clone());
        if !pinned.present {
            self.drift.insert(id.into(), gone(&pinned.version));
        }
    }

    /// The registration differs in more than an executable that is gone.
    fn differs(&self, id: &str) -> bool {
        let gone = self.pinned.get(id).map(|version| gone(version));
        self.drift.get(id).is_some_and(|r| Some(r) != gone.as_ref())
    }
}

fn gone(version: &str) -> String {
    format!("its executable, ajob {version}, is gone")
}

/// Three independent facts. None of them is derived from another.
#[derive(Serialize)]
pub struct Diagnosis {
    pub inventory: Inventory,
    pub fire: Fire,
    pub verification: Verification,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Inventory {
    Aligned,
    Drift,
    Unregistered,
}

/// The latest calendar occurrence and the scheduled receipt that describes it.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Fire {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub due_at: Option<u64>,
    #[serde(serialize_with = "outcome_or_unknown")]
    pub outcome: Option<Outcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

fn outcome_or_unknown<S: serde::Serializer>(
    outcome: &Option<Outcome>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match outcome {
        Some(outcome) => outcome.serialize(serializer),
        None => serializer.serialize_str("unknown"),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Verification {
    pub state: Verified,
    pub reason: &'static str,
    /// Copied from the receipt. `state` never claims the output was checked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification_outcome: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Verified {
    Verified,
    Failed,
    Unknown,
}

/// One job for another program. An ID, numbers and fixed words, never a reason,
/// which can carry the text of a host error.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub id: String,
    pub inventory: Inventory,
    pub due_at: Option<u64>,
    #[serde(serialize_with = "outcome_or_unknown")]
    pub outcome: Option<Outcome>,
    pub verification: Verified,
    pub next_at: Option<u64>,
    pub failure: Option<Failure>,
}

/// The latest run that ended, when it did not succeed.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Failure {
    pub outcome: Outcome,
    pub exit_code: Option<i32>,
    pub finished_at: Option<u64>,
}

/// A run in progress and a request that started nothing decide nothing, so an
/// earlier failure stays until a run succeeds. Receipts are in the order of
/// their admission. `imported` is when the legacy owner had its last success,
/// which counts until a run here decides again.
fn failure(rows: &[Receipt], decided: bool, imported: Option<u64>) -> Option<Failure> {
    let (last, finished_at) = rows.iter().rev().find_map(|row| {
        let mut copy = row.clone();
        copy.reconcile_owner();
        copy.decides().then_some((copy, row.finished_at))
    })?;
    let ended = finished_at.or(last.started_at).unwrap_or(last.admitted_at);
    // Rollback hands our own success over, and an import brings it back.
    let own = |at| rows.iter().any(|r| r.ok() && r.finished_at == Some(at));
    let succeeded = !decided && imported.is_some_and(|at| at >= ended && !own(at));
    (!last.ok() && !succeeded).then_some(Failure {
        outcome: last.process_outcome,
        exit_code: last.exit_code,
        finished_at,
    })
}

fn entry(
    id: String,
    job: Option<&Job>,
    found: Diagnosis,
    ledger: &runner::Ledger,
    state: Option<&runner::RunState>,
    imported: Option<u64>,
    at: u64,
) -> Entry {
    let decided = state.is_some_and(|s| s.decided_since_import);
    let active = job.filter(|job| job.enabled && !job.retired);
    Entry {
        due_at: found.fire.due_at,
        outcome: found.fire.outcome,
        verification: found.verification.state,
        next_at: active.and_then(|job| job.schedule.next_runs(at, 1).ok()?.pop()),
        // Without a registration the job is another owner's, or nobody's.
        failure: active
            .filter(|_| found.inventory != Inventory::Unregistered)
            .and_then(|_| failure(ledger.rows(&id), decided, imported)),
        inventory: found.inventory,
        id,
    }
}

fn diagnose(
    job: Option<&Job>,
    ledger: &runner::Ledger,
    id: &str,
    state: Option<&runner::RunState>,
    inventory: Inventory,
    at: u64,
) -> Result<Diagnosis> {
    let due_at = job
        .filter(|job| job.enabled && !job.retired)
        .and_then(|job| job.schedule.fire(at));
    let row = due_at.and_then(|fire| ledger.scheduled(id, fire));
    let (verified, reason) = match (job, due_at, &row) {
        (None, ..) => (Verified::Unknown, "no current declaration"),
        (_, None, _) => (Verified::Unknown, "no due fire"),
        (.., None) if ledger.rows(id).iter().any(|r| r.source != Source::Manual) => (
            Verified::Unknown,
            "scheduled receipts are for other fires only",
        ),
        (.., None) => (Verified::Unknown, "no scheduled receipt"),
        (Some(job), Some(fire), Some(row)) => verify(row, &digest(job)?, state, fire),
    };
    Ok(Diagnosis {
        inventory,
        fire: Fire {
            due_at,
            outcome: row.as_ref().map(|r| r.process_outcome),
            source: row.as_ref().map(|r| r.source),
            run_id: row.as_ref().map(|r| r.run_id.clone()),
        },
        verification: Verification {
            state: verified,
            reason,
            verification_outcome: row.map(|r| r.verification_outcome),
        },
    })
}

fn verify(
    row: &Receipt,
    revision: &str,
    state: Option<&runner::RunState>,
    fire: u64,
) -> (Verified, &'static str) {
    if row.job_revision != revision {
        return (Verified::Unknown, "declaration differs from run");
    }
    match row.process_outcome {
        Outcome::Exited | Outcome::Failed | Outcome::TimedOut if !row.ok() => {
            (Verified::Failed, "scheduled run did not succeed")
        }
        // A later manual success for the same fire moves the finish time
        // forward, but it does not withdraw this receipt.
        Outcome::Exited
            if row.ledger_recorded
                && row.finished_at.is_some()
                && state.is_some_and(|s| {
                    s.last_success_fire_at == Some(fire) && s.last_success_at >= row.finished_at
                }) =>
        {
            (
                Verified::Verified,
                "scheduled run succeeded for the due fire",
            )
        }
        Outcome::Exited => (Verified::Unknown, "receipt and job state disagree"),
        Outcome::Admitted | Outcome::Running => (Verified::Unknown, "scheduled run unfinished"),
        _ => (Verified::Unknown, "scheduled run has no result"),
    }
}

impl Report {
    pub fn healthy(&self) -> bool {
        self.drift.is_empty() && self.confirmed.values().all(|s| *s == "healthy")
    }
}

impl Workspace {
    pub fn status(&self, renderer: &impl Renderer) -> Result<Report> {
        self.report(renderer, None)
    }

    /// The same report with a `diagnosis` for each job. Reads only.
    pub fn diagnose(&self, renderer: &impl Renderer) -> Result<Report> {
        self.report(renderer, Some(runner::now()))
    }

    /// The jobs that ajob declares or has registered. Reads only.
    pub fn entries(&self, renderer: &impl Renderer) -> Result<Vec<Entry>> {
        let at = runner::now();
        let diagnosis = self.report(renderer, Some(at))?.diagnosis;
        let state = self.snapshot()?;
        let states = self.states()?;
        let imported = self.imported_successes(&state.evidence)?;
        let mut entries = Vec::new();
        for (id, found) in diagnosis.unwrap_or_default() {
            let job = state.jobs.get(&id);
            if job.is_some() || found.inventory != Inventory::Unregistered {
                let (last, success) = (states.get(&id), imported.get(&id).copied());
                entries.push(entry(id, job, found, &state.ledger, last, success, at));
            }
        }
        Ok(entries)
    }

    /// The same list before the first live installation and after its rollback,
    /// when there is no inventory. `None` with one. A missing inventory that a
    /// change once wrote is damage.
    pub fn declared(&self) -> Result<Option<Vec<Entry>>> {
        if self.read(SCHEDULER)?.is_some() {
            return Ok(None);
        }
        ensure!(!self.changed()?, "missing scheduler inventory");
        let state = self.snapshot_for(Some(Scheduler::default()))?;
        let states = self.states()?;
        let at = runner::now();
        let mut entries = Vec::new();
        for job in &state.jobs.jobs {
            let (id, last) = (job.id.clone(), states.get(&job.id));
            let found = Inventory::Unregistered;
            let found = diagnose(Some(job), &state.ledger, &id, last, found, at)?;
            entries.push(entry(id, Some(job), found, &state.ledger, last, None, at));
        }
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(Some(entries))
    }

    fn report(&self, renderer: &impl Renderer, diagnose_at: Option<u64>) -> Result<Report> {
        let state = self.snapshot()?;
        state.scheduler.check_mode(renderer)?;
        let mut report = Report::default();
        let states = self.states()?;
        if self.check_recovery().is_err() {
            report.unfinished = true;
            report.drift.insert("workspace".into(), UNFINISHED.into());
        }
        let guard = state.registration(renderer, self.root(), None)?;
        if let Registration::Pinned(pinned) = &guard {
            report.pin("guard", pinned);
        } else if !guard.works()
            && (!state.scheduler.for_id("guard").is_empty()
                || state.scheduler.units.iter().any(|u| u.owner == Owner::Ajob))
        {
            report.drift.insert(
                "guard".into(),
                "missing or mismatched workspace guard".into(),
            );
        }
        // Moving the registrations replaces a guard whose executable is gone.
        let mut movable = matches!(guard, Registration::Pinned(_));
        if let Some(host) = renderer.host() {
            for unit in &state.scheduler.units {
                let reason = match host.observe(unit) {
                    Ok(o) if o.loaded() => continue,
                    Ok(o) if o.files.values().any(Option::is_none) => {
                        "registration file missing".into()
                    }
                    Ok(o) if o.files.values().any(|v| *v == Some(false)) => {
                        "registration file differs".into()
                    }
                    Ok(_) => "registration not loaded".into(),
                    Err(error) => {
                        report.errors.insert(unit.id.clone());
                        error.to_string()
                    }
                };
                movable &= !unit.guard;
                report.drift.insert(unit.id.clone(), reason);
            }
        }
        report.guard_blocks = report.drift.contains_key("guard")
            && !movable
            && !state.scheduler.for_id("guard").is_empty();
        let mut ids = state.ids();
        ids.extend(states.keys().cloned());
        let mut aligned = BTreeSet::new();
        for id in ids.clone() {
            // Suppressed requests carry placeholder steps, not new results.
            if let Some(row) = state
                .ledger
                .rows(&id)
                .iter()
                .rfind(|r| r.executed() || r.process_outcome == Outcome::Deferred)
                && !row.steps.is_empty()
            {
                report.steps.insert(id.clone(), row.steps.clone());
            }
            if report.drift.contains_key(&id) {
                continue;
            }
            let units = state.scheduler.for_id(&id);
            let registered = units.iter().any(|u| u.owner == Owner::Ajob);
            let Some(job) = state.jobs.get(&id) else {
                if registered || state.legacy.get(&id).is_none() {
                    report
                        .drift
                        .insert(id, "orphaned unit, receipt or state".into());
                } else {
                    let reason = state
                        .candidate(self.root(), &id, crate::Action::Import)
                        .err()
                        .unwrap_or("awaiting import");
                    report.deferred.insert(id, reason);
                }
                continue;
            };
            if let Some(reason) = state.hold(job) {
                if registered {
                    report.drift.insert(id, reason.into());
                } else {
                    report.deferred.insert(id, reason);
                }
                continue;
            }
            let registration = match state.registration(renderer, self.root(), Some(job)) {
                Ok(registration) => registration,
                Err(error) => {
                    report.errors.insert(id.clone());
                    report.drift.insert(id, error.to_string());
                    continue;
                }
            };
            if let Registration::Pinned(pinned) = &registration {
                report.pin(&id, pinned);
                if !pinned.present {
                    continue;
                }
            }
            if !registration.works() {
                if !registered
                    && let Err(reason) = state.candidate(self.root(), &id, crate::Action::Install)
                {
                    report.install_blocks.insert(id.clone(), reason);
                }
                report
                    .drift
                    .insert(id, "missing, duplicate or mismatched unit".into());
                continue;
            }
            aligned.insert(id.clone());
            if state.ledger.interrupted(&id) {
                report.drift.insert(id, "active or incomplete run".into());
                continue;
            }
            let revision = digest(job)?;
            let latest = state.ledger.rows(&id).iter().rev().find(|r| r.executed());
            let status = match latest {
                Some(r) if r.job_revision != revision => "declaration differs from run",
                Some(r)
                    if r.exit_code == Some(0)
                        && r.ledger_recorded
                        && states.get(&id).is_some_and(|s| {
                            s.last_success_at == r.finished_at && s.last_exit_code == Some(0)
                        }) =>
                {
                    if state.scheduler.backend.is_some() {
                        match r.source {
                            crate::Source::Manual => "scheduled success required",
                            _ if report.drift.contains_key("guard") => "workspace guard drift",
                            _ => "healthy",
                        }
                    } else if state.scheduler.health.get(&id) == Some(&r.run_id) {
                        "healthy"
                    } else {
                        "missing matching health evidence"
                    }
                }
                _ => "successful run required",
            };
            report.confirmed.insert(id, status);
        }
        report.move_blocked = state
            .scheduler
            .units
            .iter()
            .any(|u| u.owner == Owner::Ajob && report.differs(&u.id));
        // A separate pass, because the loop above stops at the first reason.
        if let Some(at) = diagnose_at {
            let mut all = BTreeMap::new();
            for id in ids {
                let inventory = if aligned.contains(&id) {
                    Inventory::Aligned
                } else if state
                    .scheduler
                    .for_id(&id)
                    .iter()
                    .any(|u| u.owner == Owner::Ajob)
                {
                    Inventory::Drift
                } else {
                    Inventory::Unregistered
                };
                let job = state.jobs.get(&id);
                let diagnosis = diagnose(job, &state.ledger, &id, states.get(&id), inventory, at)?;
                all.insert(id, diagnosis);
            }
            report.diagnosis = Some(all);
        }
        Ok(report)
    }
}
