use crate::{
    Action, Workspace,
    model::*,
    runner::{Receipt, RunState},
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, path::Path};

pub(crate) fn legacy_path(id: &str) -> String {
    format!(".maru/jobs-state/{id}.json")
}

#[derive(Default, Serialize)]
pub(crate) struct Evidence {
    pub state: Option<String>,
    pub receipts: Option<String>,
    pub queued: bool,
    pub unreadable: bool,
}

impl Workspace {
    pub(crate) fn evidence(&self, legacy: &Jobs) -> BTreeMap<String, Evidence> {
        legacy
            .jobs
            .iter()
            .map(|job| {
                let id = &job.id;
                let state = self.read(&legacy_path(id));
                let receipts = self.read(&format!(".maru/jobs-state/{id}.receipts.json"));
                let queue = self
                    .root()
                    .join(format!(".maru/jobs-state/{id}.manual-requests"));
                let queued = queue.is_symlink()
                    || match fs::read_dir(queue) {
                        Ok(mut entries) => entries.next().is_some(),
                        Err(err) => err.kind() != std::io::ErrorKind::NotFound,
                    };
                (
                    id.clone(),
                    Evidence {
                        unreadable: state.is_err() || receipts.is_err(),
                        state: state.ok().flatten(),
                        receipts: receipts.ok().flatten(),
                        queued,
                    },
                )
            })
            .collect()
    }
}

impl Snapshot {
    pub fn check_labels(&self, root: &Path, job: &Job, owner: Owner) -> bool {
        let hash = format!("{:x}", Sha256::digest(root.as_os_str().as_encoded_bytes()));
        let (label, guard) = if owner == Owner::Maru {
            let suffix = format!("{}.{}", job.id, &hash[..8]);
            (
                format!("com.maru.job.{suffix}"),
                (job.schedule.recovery_mode == Mode::MissedFire)
                    .then(|| format!("com.maru.job.guard.{suffix}")),
            )
        } else {
            (
                job.external_label.clone().unwrap_or_default(),
                job.external_guard.clone(),
            )
        };
        let units = self.scheduler.for_id(&job.id);
        let main_ok = units.iter().any(|u| !u.guard && u.label == label);
        let guard_ok = match guard {
            Some(label) => units.iter().any(|u| u.guard && u.label == label),
            None => !units.iter().any(|u| u.guard),
        };
        main_ok && guard_ok
    }
}

impl Evidence {
    fn check(&self) -> Option<&'static str> {
        if self.unreadable {
            return Some("unreadable legacy evidence");
        }
        if self.queued {
            return Some("queued manual requests");
        }
        if let Some(text) = &self.receipts {
            let Ok(rows) = serde_json::from_str::<Vec<Receipt>>(text) else {
                return Some("unreadable legacy receipts");
            };
            if rows.iter().any(|r| !r.executed() || !r.ledger_recorded)
                || rows.last().is_some_and(|r| r.exit_code != Some(0))
            {
                return Some("active, uncertain or unsuccessful legacy run");
            }
        }
        if let Some(text) = &self.state {
            let Ok(state) = serde_json::from_str::<RunState>(text) else {
                return Some("unreadable legacy state");
            };
            if state.last_exit_code.is_some_and(|code| code != 0) {
                return Some("review last exit");
            }
        }
        None
    }
}

impl Snapshot {
    pub fn hold(&self, job: &Job) -> Option<&'static str> {
        if job.id == "calendar-sync" {
            return Some("calendar reconciliation pending");
        }
        if job.retired {
            return Some("retired");
        }
        if !job.enabled {
            return Some("disabled");
        }
        if self.legacy.get(&job.id).is_some() {
            return Some("legacy ownership unresolved");
        }
        None
    }

    pub fn candidate(
        &self,
        root: &Path,
        id: &str,
        action: Action,
    ) -> std::result::Result<&Job, &'static str> {
        if self.ledger.interrupted(id) {
            return Err("active or interrupted run");
        }
        if action == Action::Import {
            let job = self.legacy.get(id).ok_or("missing legacy declaration")?;
            if self.jobs.get(id).is_some() {
                return Err("already declared");
            }
            if job.id == "calendar-sync" {
                return Err("calendar reconciliation pending");
            }
            if job.retired || !job.enabled {
                return Err("disabled or retired");
            }
            if job.external_label.is_some() {
                return Err("external ownership requires explicit declaration");
            }
            if let Some(reason) = self.evidence[id]
                .check()
                .or_else(|| self.check_legacy(root, job, Owner::Maru))
            {
                return Err(reason);
            }
            return Ok(job);
        }
        let job = self.jobs.get(id).ok_or("missing explicit declaration")?;
        if let Some(reason) = self.hold(job) {
            return Err(reason);
        }
        let units = self.scheduler.for_id(id);
        if units.iter().any(|u| u.owner != Owner::Ajob) {
            if job.external_label.is_none() {
                return Err("unresolved legacy runner");
            }
            if let Some(reason) = self.check_legacy(root, job, Owner::External) {
                return Err(reason);
            }
        } else if units.len() > 1 || (units.is_empty() && job.external_label.is_some()) {
            return Err("unresolved registration");
        }
        Ok(job)
    }
}
