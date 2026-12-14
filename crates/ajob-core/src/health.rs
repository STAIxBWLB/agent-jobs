use crate::{Renderer, Workspace, digest, model::*};
use anyhow::Result;
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Serialize, Default)]
pub struct Report {
    pub confirmed: BTreeMap<String, &'static str>,
    pub deferred: BTreeMap<String, &'static str>,
    pub drift: BTreeMap<String, String>,
}

impl Report {
    pub fn healthy(&self) -> bool {
        self.drift.is_empty() && self.confirmed.values().all(|s| *s == "healthy")
    }
}

impl Workspace {
    pub fn status(&self, renderer: &impl Renderer) -> Result<Report> {
        let state = self.snapshot()?;
        let mut report = Report::default();
        let states = self.states()?;
        if self.check_recovery().is_err() {
            report.drift.insert(
                "workspace".into(),
                "unfinished change, review rollback".into(),
            );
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
        let mut ids = state.ids();
        ids.extend(states.keys().cloned());
        for id in ids {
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
                    report.drift.insert(id, error.to_string());
                    continue;
                }
            };
            if units != [&expected] {
                report
                    .drift
                    .insert(id, "missing, duplicate or mismatched unit".into());
                continue;
            }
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
                    if state.scheduler.health.get(&id) == Some(&r.run_id) {
                        "healthy"
                    } else {
                        "missing matching health evidence"
                    }
                }
                _ => "successful run required",
            };
            report.confirmed.insert(id, status);
        }
        Ok(report)
    }
}
