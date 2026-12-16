use crate::{
    Action, Workspace,
    model::*,
    runner::{HISTORY_LIMIT, Outcome, Receipt, RunState},
};
use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File, TryLockError},
    path::Path,
};

/// What to do when rollback cannot prove that a completed fire would not run
/// again. Never advise running the payload or bypassing the guard.
pub(crate) const MANUAL_RECOVERY: &str = concat!(
    "Nothing changed. For manual recovery, keep the original files and backups. ",
    "Compare .ajob/recovery.json, .ajob/state.json, .maru/jobs-state, both receipt histories ",
    "and the job's external effects. Check registrations to verify which runner owns the job. ",
    "Reconcile discrepancies before reactivating either runner. ",
    "Never execute the payload to recreate evidence and never bypass the guard."
);

pub(crate) fn legacy_path(id: &str) -> String {
    format!(".maru/jobs-state/{id}.json")
}

// Maru checks manual requests under run, enqueues under manual-requests
// then state, and saves reconciled receipts under state then receipts.
const LEGACY_LOCKS: [&str; 4] = ["run", "manual-requests", "state", "receipts"];

pub(crate) struct LegacyLocks {
    _files: Vec<File>,
}

impl Workspace {
    pub(crate) fn legacy_locks(&self, ids: &[String]) -> anyhow::Result<LegacyLocks> {
        let mut ids: Vec<_> = ids.iter().map(String::as_str).collect();
        ids.sort_unstable();
        ids.dedup();
        ensure!(ids.iter().all(|id| valid_id(id)), "invalid legacy job ID");
        if !ids.is_empty() {
            fs::create_dir_all(self.root().join(".maru/jobs-state"))
                .context("cannot create legacy lock directory")?;
        }

        // Detect a busy writer before creating any missing lock files. If some
        // are absent, reacquire the entire set in order, still without waiting.
        let mut files = self.try_legacy_locks(&ids, false)?;
        if files.len() != ids.len() * LEGACY_LOCKS.len() {
            drop(files);
            files = self.try_legacy_locks(&ids, true)?;
        }
        Ok(LegacyLocks { _files: files })
    }

    fn try_legacy_locks(&self, ids: &[&str], create: bool) -> anyhow::Result<Vec<File>> {
        let mut held = Vec::new();
        for id in ids {
            for kind in LEGACY_LOCKS {
                let name = format!(".maru/jobs-state/{id}.{kind}.lock");
                let path = self.root().join(&name);
                ensure!(!path.is_symlink(), "refusing linked lock file {name}");
                let mut options = File::options();
                options.write(true).create(create);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options
                        .mode(0o600)
                        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
                }
                let file = match options.open(path) {
                    Err(e) if !create && e.kind() == std::io::ErrorKind::NotFound => continue,
                    result => result.with_context(|| format!("cannot open {name}"))?,
                };
                ensure!(
                    file.metadata()?.is_file(),
                    "expected a regular lock file {name}"
                );
                match file.try_lock() {
                    Ok(()) => held.push(file),
                    Err(TryLockError::WouldBlock) => anyhow::bail!(
                        "Legacy job {id} is busy ({kind} lock held). Retry after the writer finishes."
                    ),
                    Err(TryLockError::Error(e)) => {
                        return Err(e).with_context(|| format!("cannot lock {name}"));
                    }
                }
            }
        }
        Ok(held)
    }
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

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LegacyState {
    pub agent_enabled: Option<bool>,
    #[serde(flatten)]
    pub run: RunState,
}

impl Evidence {
    pub fn checked_state(&self) -> Result<LegacyState, &'static str> {
        if self.unreadable {
            return Err("unreadable legacy evidence");
        }
        if self.queued {
            return Err("queued manual requests");
        }
        let mut state = match &self.state {
            None => LegacyState::default(),
            Some(text) => {
                serde_json::from_str::<LegacyState>(text).map_err(|_| "unreadable legacy state")?
            }
        };
        if state.run.last_exit_code.is_some_and(|code| code != 0) {
            return Err("review last exit");
        }
        if let Some(text) = &self.receipts {
            // Native step fields must not broaden Maru's receipt format,
            // even for an empty list. Keep duplicate-key checks on the original.
            let raw: Vec<serde_json::Value> =
                serde_json::from_str(text).map_err(|_| "unreadable legacy receipts")?;
            if raw.iter().any(|row| row.get("steps").is_some()) {
                return Err("unreadable legacy receipts");
            }
            let rows: Vec<Receipt> =
                serde_json::from_str(text).map_err(|_| "unreadable legacy receipts")?;
            // Maru retains finished interruptions after a successful retry.
            // Only a later ledger-backed exit settles them, never a skip.
            let last_success = rows
                .iter()
                .rposition(|r| r.executed() && r.ok() && r.ledger_recorded);
            if rows.len() > HISTORY_LIMIT
                || rows.iter().enumerate().any(|(i, r)| {
                    r.finished_at.is_none()
                        || matches!(
                            r.process_outcome,
                            Outcome::Admitted
                                | Outcome::Running
                                | Outcome::TimedOut
                                | Outcome::Deferred
                                | Outcome::CoolingDown
                                | Outcome::SkippedUnchanged
                                | Outcome::NotStarted
                        )
                        || (r.process_outcome == Outcome::Interrupted
                            && last_success.is_none_or(|at| at <= i))
                        || (r.executed() && !r.ledger_recorded)
                })
            {
                return Err("active or uncertain legacy run");
            }
            if let Some(last) = rows.iter().rev().find(|r| r.executed()) {
                if !last.ok() {
                    return Err("review last legacy run");
                }
                if state.run.last_success_at.is_none()
                    || state.run.last_success_at == last.finished_at
                {
                    state.run.last_success_at = last.finished_at;
                    state.run.last_success_fire_at =
                        state.run.last_success_fire_at.or(last.scheduled_fire_at);
                }
            }
        }
        Ok(state)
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
        let old = self.legacy.get(&job.id);
        if self.imported.contains(&job.id) {
            let Some(old) = old else {
                return Some("missing or invalid legacy manifest");
            };
            if old.enabled || old.retired {
                return Some("legacy ownership unresolved");
            }
            match self.evidence[&job.id].checked_state() {
                Err(reason) => return Some(reason),
                Ok(state) if state.agent_enabled != Some(false) => {
                    return Some("legacy state no longer disabled");
                }
                _ => {}
            }
        } else if old.is_some() {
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
        if self.ledger.change_blocker(id).is_some() {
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
            let state = self.evidence[id].checked_state()?;
            if job.retired || !state.agent_enabled.unwrap_or(job.enabled) {
                return Err("disabled or retired");
            }
            if job.external_label.is_some() {
                return Err("external ownership requires explicit declaration");
            }
            if let Some(reason) = self.check_legacy(root, job, Owner::Maru) {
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

// Private journal data. Only selected IDs are writable, never journal-supplied paths.
#[derive(Serialize, Deserialize)]
struct Replacement {
    before: Option<String>,
    after: String,
}

impl Replacement {
    fn matches(&self, current: &Option<String>, applied: bool) -> bool {
        current.as_ref() == Some(&self.after) || (!applied && current == &self.before)
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Migration {
    manifest: Replacement,
    states: BTreeMap<String, Replacement>,
    jobs: Replacement,
}

impl Snapshot {
    pub fn projected_jobs(&self, selected: &[String]) -> anyhow::Result<String> {
        let mut proposed = self.jobs.clone();
        for id in selected {
            let mut job = self
                .legacy
                .get(id)
                .context("missing legacy declaration")?
                .clone();
            // Only effectively enabled jobs can reach this projection.
            job.enabled = true;
            proposed.jobs.push(job);
        }
        toml::to_string_pretty(&proposed)
            .map_err(|_| anyhow::anyhow!("cannot project schema 2 declarations"))
    }

    pub fn migration(&self, selected: &[String]) -> anyhow::Result<Migration> {
        let original = self
            .files
            .maru
            .as_ref()
            .context("missing legacy manifest")?;
        let mut manifest: serde_json::Value = serde_json::from_str(original)?;
        let mut states = BTreeMap::new();
        for row in manifest["jobs"]
            .as_array_mut()
            .context("missing legacy jobs")?
        {
            let id = row["id"]
                .as_str()
                .context("missing legacy job ID")?
                .to_owned();
            if !selected.contains(&id) {
                continue;
            }
            row["enabled"] = false.into();
            let before = self.evidence[&id].state.clone();
            let mut state: serde_json::Value =
                serde_json::from_str(before.as_deref().unwrap_or("{}"))?;
            state["agentEnabled"] = false.into();
            states.insert(
                id,
                Replacement {
                    before,
                    after: serde_json::to_string_pretty(&state)?,
                },
            );
        }
        ensure!(states.len() == selected.len(), "legacy selection changed");
        Ok(Migration {
            manifest: Replacement {
                before: Some(original.clone()),
                after: serde_json::to_string_pretty(&manifest)?,
            },
            states,
            jobs: Replacement {
                before: self.files.jobs.clone(),
                after: self.projected_jobs(selected)?,
            },
        })
    }
}

impl Migration {
    /// An interrupted rollback may already have written the carried state.
    pub fn matches(
        &self,
        snapshot: &Snapshot,
        applied: bool,
        carried: &BTreeMap<String, Carried>,
    ) -> anyhow::Result<bool> {
        if !self.manifest.matches(&snapshot.files.maru, applied)
            || !self.jobs.matches(&snapshot.files.jobs, applied)
        {
            return Ok(false);
        }
        for (id, update) in &self.states {
            let Some(evidence) = snapshot.evidence.get(id) else {
                return Ok(false);
            };
            if let Err(reason) = evidence.checked_state() {
                anyhow::bail!(
                    "Rollback blocked for {id} ({reason}). Review Maru job state before retrying."
                );
            }
            if !update.matches(&evidence.state, applied) {
                // An existing original state never disappears during recovery.
                if update.before.is_some() && evidence.state.is_none() {
                    anyhow::bail!(
                        "Rollback blocked for {id}. Its original Maru state file is missing although it existed before the import, which is not a state recovery can produce. {MANUAL_RECOVERY}"
                    );
                }
                // Only an unapplied change may already hold the carried state.
                if !applied
                    && let Some(saved) = update.carry(id, carried.get(id).copied())?
                    && evidence.state.as_ref() == Some(&saved)
                {
                    continue;
                }
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn publish(&self, workspace: &Workspace) -> anyhow::Result<()> {
        workspace.write(MARU, self.manifest.after.as_bytes())?;
        for (id, update) in &self.states {
            workspace.write(&legacy_path(id), update.after.as_bytes())?;
        }
        workspace.write(JOBS, self.jobs.after.as_bytes())
    }

    /// Restore the original files. A carried success replaces only the legacy
    /// success pair in the original state and keeps every other field.
    pub fn restore(
        &self,
        workspace: &Workspace,
        carried: &BTreeMap<String, Carried>,
    ) -> anyhow::Result<()> {
        workspace.restore(JOBS, self.jobs.before.as_deref())?;
        for (id, update) in &self.states {
            ensure!(valid_id(id), "invalid legacy journal ID");
            match update.carry(id, carried.get(id).copied())? {
                Some(text) => workspace.write(&legacy_path(id), text.as_bytes())?,
                None => workspace.restore(&legacy_path(id), update.before.as_deref())?,
            }
        }
        workspace.restore(MARU, self.manifest.before.as_deref())
    }

    /// The selected jobs whose restored legacy state gains a carried success.
    pub fn carries(&self, carried: &BTreeMap<String, Carried>) -> anyhow::Result<Vec<String>> {
        let mut out = vec![];
        for (id, update) in &self.states {
            if update.carry(id, carried.get(id).copied())?.is_some() {
                out.push(id.clone());
            }
        }
        Ok(out)
    }

    /// Whether this success would change the restored legacy state for `id`.
    pub fn would_carry(&self, id: &str, carried: Carried) -> anyhow::Result<bool> {
        match self.states.get(id) {
            Some(update) => Ok(update.carry(id, Some(carried))?.is_some()),
            None => Ok(false),
        }
    }

    /// The installed declarations this import projected into jobs.toml.
    pub fn installed_jobs(&self) -> anyhow::Result<Jobs> {
        toml::from_str(&self.jobs.after).map_err(|_| {
            anyhow::anyhow!("Rollback blocked. Unreadable projected declarations in the journal. {MANUAL_RECOVERY}")
        })
    }

    /// The raw success pair in the original legacy state for `id`.
    pub fn original_pair(&self, id: &str) -> anyhow::Result<(Option<u64>, Option<u64>)> {
        let prior = self.original_state(id)?;
        Ok((prior.last_success_fire_at, prior.last_success_at))
    }

    /// The original legacy run state for `id`, as the legacy runner reads it.
    pub fn original_state(&self, id: &str) -> anyhow::Result<RunState> {
        let Some(update) = self.states.get(id) else {
            return Ok(RunState::default());
        };
        let unreadable = || {
            anyhow::anyhow!(
                "Rollback blocked for {id}. The original Maru state in the recovery journal cannot be read. {MANUAL_RECOVERY}"
            )
        };
        let value: serde_json::Value =
            serde_json::from_str(update.before.as_deref().unwrap_or("{}"))
                .map_err(|_| unreadable())?;
        ensure!(value.is_object(), unreadable());
        serde_json::from_value(value).map_err(|_| unreadable())
    }

    pub fn ids(&self) -> impl Iterator<Item = &String> {
        self.states.keys()
    }
}

/// A fire covered by a successful ajob run, with its completion time.
/// Ordered by fire, then completion, like the legacy success pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct Carried {
    pub fire: u64,
    pub at: u64,
}

impl Replacement {
    /// The original legacy state with a strictly newer success pair, or None to
    /// restore the original bytes unchanged.
    fn carry(&self, id: &str, carried: Option<Carried>) -> anyhow::Result<Option<String>> {
        let Some(carried) = carried else {
            return Ok(None);
        };
        let refuse = || {
            anyhow::anyhow!(
                "Rollback blocked for {id}. ajob completed scheduled fire {} but the original Maru state cannot record it. Review the Maru job state before retrying.",
                carried.fire
            )
        };
        let mut state: serde_json::Value =
            serde_json::from_str(self.before.as_deref().unwrap_or("{}")).map_err(|_| refuse())?;
        ensure!(state.is_object(), refuse());
        let prior: RunState = serde_json::from_value(state.clone()).map_err(|_| refuse())?;
        let prior = prior
            .last_success_fire_at
            .zip(prior.last_success_at)
            .filter(|(fire, at)| at >= fire)
            .map(|(fire, at)| Carried { fire, at });
        if prior.is_some_and(|prior| prior >= carried) {
            return Ok(None);
        }
        state["lastSuccessAt"] = carried.at.into();
        state["lastSuccessFireAt"] = carried.fire.into();
        Ok(Some(serde_json::to_string_pretty(&state)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn replacement(before: Option<&str>) -> Replacement {
        Replacement {
            before: before.map(str::to_owned),
            after: String::new(),
        }
    }

    #[test]
    fn carry_never_regresses_or_invents_legacy_success() {
        let new = Some(Carried { fire: 100, at: 130 });
        // No ajob success keeps the original bytes.
        assert!(replacement(Some("{}")).carry("a", None).unwrap().is_none());
        // Newer or equal legacy success wins.
        for prior in [
            r#"{"lastSuccessAt":300,"lastSuccessFireAt":200}"#,
            r#"{"lastSuccessAt":130,"lastSuccessFireAt":100}"#,
        ] {
            assert!(replacement(Some(prior)).carry("a", new).unwrap().is_none());
        }
        // An older or incoherent pair is replaced, other fields kept.
        for prior in [
            Some(r#"{"lastSuccessAt":90,"lastSuccessFireAt":80,"x":{"y":1},"agentEnabled":true}"#),
            Some(r#"{"lastSuccessAt":1,"lastSuccessFireAt":500,"x":{"y":1},"agentEnabled":true}"#),
        ] {
            let text = replacement(prior).carry("a", new).unwrap().unwrap();
            let v: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(v["lastSuccessAt"], 130);
            assert_eq!(v["lastSuccessFireAt"], 100);
            assert_eq!(v["x"]["y"], 1);
            assert_eq!(v["agentEnabled"], true);
        }
        // A missing original state gains only the pair.
        let text = replacement(None).carry("a", new).unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text).unwrap(),
            serde_json::json!({"lastSuccessAt":130,"lastSuccessFireAt":100})
        );
        // Unreadable originals refuse rather than guess.
        for prior in ["not json", "[1]", r#"{"lastSuccessAt":"x"}"#] {
            let err = replacement(Some(prior)).carry("a", new).unwrap_err();
            assert!(err.to_string().contains("Rollback blocked for a"));
        }
    }
}
