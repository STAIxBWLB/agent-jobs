use crate::{Outcome, Receipt, Renderer, Source, StepReceipt, Workspace, digest, model::*, runner};
use anyhow::Result;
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

    fn report(&self, renderer: &impl Renderer, diagnose_at: Option<u64>) -> Result<Report> {
        let state = self.snapshot()?;
        state.scheduler.check_mode(renderer)?;
        let mut report = Report::default();
        let states = self.states()?;
        if self.check_recovery().is_err() {
            report.unfinished = true;
            report.drift.insert("workspace".into(), UNFINISHED.into());
        }
        if !state.guard_ok(&renderer.render(self.root(), None)?)
            && (!state.scheduler.for_id("guard").is_empty()
                || state.scheduler.units.iter().any(|u| u.owner == Owner::Ajob))
        {
            report.drift.insert(
                "guard".into(),
                "missing or mismatched workspace guard".into(),
            );
        }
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
                report.drift.insert(unit.id.clone(), reason);
            }
        }
        report.guard_blocks =
            report.drift.contains_key("guard") && !state.scheduler.for_id("guard").is_empty();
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
            let expected = match renderer.render(self.root(), Some(job)) {
                Ok(unit) => unit,
                Err(error) => {
                    report.errors.insert(id.clone());
                    report.drift.insert(id, error.to_string());
                    continue;
                }
            };
            if units != [&expected] {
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
