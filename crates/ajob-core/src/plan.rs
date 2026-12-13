use crate::{
    Workspace, digest,
    legacy::{Carried, Migration},
    model::*,
    runner::{RunState, STATE, States, now},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const RECOVERY: &str = ".ajob/recovery.json";

#[derive(Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Import,
    Install,
    Start,
    Rollback,
}

#[derive(Serialize)]
pub struct Plan {
    pub action: Action,
    pub selected: Vec<String>,
    pub excluded: BTreeMap<String, &'static str>,
    pub units: Vec<Unit>,
    pub retire: Vec<String>,
    pub environment_keys: BTreeMap<String, Vec<String>>,
    pub fingerprint: String,
    pub applied: bool,
    pub declaration_hash: Option<String>,
    /// Rollback only: the scheduled fire ajob completed that the restored
    /// legacy state records, so the legacy runner skips that same fire.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub carried_success: BTreeMap<String, u64>,
}

// A migration also journals both legacy flags and the projected declarations.
#[derive(Serialize, Deserialize)]
struct Change {
    declarations: String,
    #[serde(default)]
    migration: Option<Migration>,
    before: String,
    retired: String,
    after: String,
    selected: Vec<String>,
    applied: bool,
    fingerprint: String,
    agent: bool,
    prior_state: Option<String>,
    initial_state: String,
    // Journaled before rollback writes, so recovery keeps the evidence even
    // after the local state file has been restored.
    // None until a rollback of this change starts.
    #[serde(default)]
    carried: Option<BTreeMap<String, Carried>>,
    // When the change was prepared. Receipts admitted since then ran under it.
    #[serde(default)]
    prepared_at: Option<u64>,
}

impl Workspace {
    fn history(&self) -> Result<Vec<Change>> {
        Ok(self
            .read(RECOVERY)?
            .map(|s| serde_json::from_str(&s))
            .transpose()?
            .unwrap_or_default())
    }

    pub(crate) fn imported_ids(&self) -> Result<std::collections::BTreeSet<String>> {
        Ok(self
            .history()?
            .into_iter()
            .filter(|change| change.migration.is_some())
            .flat_map(|change| change.selected)
            .collect())
    }

    pub(crate) fn check_recovery(&self) -> Result<()> {
        ensure!(
            self.history()?.last().is_none_or(|c| c.applied),
            "unfinished change, review rollback first"
        );
        Ok(())
    }

    pub fn change(
        &self,
        renderer: &impl Renderer,
        action: Action,
        ids: &[String],
        confirm: Option<&str>,
        agent: bool,
    ) -> Result<Plan> {
        let mut history = self.history()?;
        let (mut state, mut plan) = self.assess(renderer, action, ids, agent, &history)?;
        let Some(confirm) = confirm else {
            return Ok(plan);
        };
        ensure!(
            confirm == plan.fingerprint,
            "stale confirmation, preview again"
        );
        if plan.selected.is_empty() {
            return Ok(plan);
        }
        // Legacy writers coordinate through per-job locks, not the workspace lock.
        // Take them only for a confirmed ownership change, so preview and stale
        // confirmations create no lock files. Revalidate while protected and hold
        // them through publication and any immediate recovery.
        let legacy_ids: Vec<String> = match action {
            Action::Import => plan.selected.clone(),
            Action::Rollback => history
                .last()
                .filter(|c| c.migration.is_some())
                .map(|c| c.selected.clone())
                .unwrap_or_default(),
            _ => vec![],
        };
        let _legacy = self.legacy_locks(&legacy_ids)?;
        if !legacy_ids.is_empty() {
            history = self.history()?;
            let (fresh_state, fresh) = self.assess(renderer, action, ids, agent, &history)?;
            ensure!(
                fresh.fingerprint == plan.fingerprint,
                "legacy evidence changed after preview, preview again"
            );
            (state, plan) = (fresh_state, fresh);
        }
        if action == Action::Rollback {
            self.rollback(&mut history)?;
        } else {
            let change = state.prepare(&plan, agent, self.read(STATE)?)?;
            history.push(change);
            self.save(RECOVERY, &history)?;
            if let Err(error) = self.activate(&state.scheduler, history.last().unwrap()) {
                self.rollback(&mut history)
                    .context("activation failed, review rollback")?;
                return Err(error).context("activation failed, restored previous state");
            }
            history.last_mut().unwrap().applied = true;
            self.save(RECOVERY, &history)?;
        }
        plan.applied = true;
        Ok(plan)
    }

    fn assess(
        &self,
        renderer: &impl Renderer,
        action: Action,
        ids: &[String],
        agent: bool,
        history: &[Change],
    ) -> Result<(Snapshot, Plan)> {
        let mut plan = Plan {
            action,
            declaration_hash: None,
            selected: vec![],
            excluded: BTreeMap::new(),
            units: vec![],
            environment_keys: BTreeMap::new(),
            retire: vec![],
            fingerprint: String::new(),
            applied: false,
            carried_success: BTreeMap::new(),
        };
        let state = self.snapshot()?;
        ensure!(
            action != Action::Import || !state.invalid_legacy,
            "invalid or unreadable schema 2 manifest"
        );
        if action == Action::Rollback {
            if let Some(change) = history.last() {
                self.review_restore(&state, change, &mut plan)?;
            }
        } else {
            self.check_recovery()?;
            self.preview(renderer, &state, ids, &mut plan)?;
        }
        plan.fingerprint = digest(&(
            self.root(),
            &plan,
            ids,
            &state.files,
            &state.evidence,
            self.read(crate::runner::STATE)?,
            self.read(LEDGER)?,
            self.read(RECOVERY)?,
            agent,
        ))?;
        Ok((state, plan))
    }

    fn preview(
        &self,
        renderer: &impl Renderer,
        state: &Snapshot,
        ids: &[String],
        plan: &mut Plan,
    ) -> Result<()> {
        let guard = renderer.render(self.root(), None)?;
        let existing = state.scheduler.for_id("guard");
        let guard_missing = existing.is_empty();
        let guard_drift = !guard_missing && !state.guard_ok(&guard);
        let mut all = state.ids();
        all.extend(ids.iter().cloned());
        for id in all {
            let decision = if !ids.is_empty() && !ids.contains(&id) {
                Err("not selected")
            } else if guard_drift {
                Err("workspace guard differs")
            } else {
                state.candidate(self.root(), &id, plan.action)
            };
            match decision {
                Err(reason) => {
                    plan.excluded.insert(id, reason);
                }
                Ok(job) => {
                    plan.environment_keys.insert(
                        id.clone(),
                        job.program
                            .env
                            .keys()
                            .chain(job.program.secret_env.keys())
                            .cloned()
                            .collect(),
                    );
                    let mut replacement = job.clone();
                    if plan.action == Action::Import {
                        replacement.enabled = true;
                    }
                    let unit = renderer.render(self.root(), Some(&replacement))?;
                    let prior = state.scheduler.for_id(&id);
                    if prior == [&unit] && !guard_missing {
                        plan.excluded.insert(id, "already active");
                        continue;
                    }
                    if prior.iter().any(|u| u.owner == Owner::Ajob && *u != &unit) {
                        plan.excluded.insert(
                            id,
                            "replacement differs. If edited, restore the installed declaration, roll back, then edit and reinstall.",
                        );
                        continue;
                    }
                    plan.retire.extend(
                        prior
                            .iter()
                            .filter(|u| u.owner != Owner::Ajob)
                            .map(|u| u.label.clone()),
                    );
                    plan.units.push(unit);
                    plan.selected.push(id);
                }
            }
        }
        if plan.action == Action::Import && !plan.selected.is_empty() {
            let text = state.projected_jobs(&plan.selected)?;
            plan.declaration_hash = Some(digest(&text)?);
        }
        if guard_missing && !plan.selected.is_empty() {
            plan.units.push(guard);
        }
        Ok(())
    }

    fn activate(&self, scheduler: &Scheduler, change: &Change) -> Result<()> {
        self.write(SCHEDULER, change.retired.as_bytes())?;
        if let Some(migration) = &change.migration {
            migration.publish(self)?;
        }
        self.write(STATE, change.initial_state.as_bytes())?;
        if scheduler
            .fail_activation
            .as_ref()
            .is_some_and(|id| change.selected.contains(id) || id == "guard")
        {
            bail!("simulated scheduler refused activation");
        }
        self.write(SCHEDULER, change.after.as_bytes())
    }

    fn review_restore(&self, state: &Snapshot, change: &Change, plan: &mut Plan) -> Result<()> {
        ensure!(
            match &change.migration {
                Some(migration) => {
                    migration.matches(
                        state,
                        change.applied,
                        &change.carried.clone().unwrap_or_default(),
                    )?
                }
                None => change.declarations == state.declarations_hash()?,
            },
            "declarations changed. First restore the installed declaration, roll back later changes and this installation in reverse order, then edit and reinstall."
        );
        let original: Scheduler = serde_json::from_str(&change.before)?;
        let retired: Scheduler = serde_json::from_str(&change.retired)?;
        let expected: Scheduler = serde_json::from_str(&change.after)?;
        ensure!(
            state.scheduler.units == expected.units
                || (!change.applied
                    && (state.scheduler.units == original.units
                        || state.scheduler.units == retired.units)),
            "registrations changed, reconcile before rollback"
        );
        for id in &change.selected {
            if let Some(row) = state.ledger.change_blocker(id) {
                let guidance = row.missing_child_guidance().unwrap_or(
                    "Check the active run and job logs. Retry rollback once the run has settled.",
                );
                bail!("Rollback blocked for {id}. {guidance}");
            }
        }
        if let Some(migration) = &change.migration {
            let carried = self.carry(change)?;
            for id in migration.carries(&carried)? {
                plan.carried_success.insert(id.clone(), carried[&id].fire);
            }
        }
        plan.selected.clone_from(&change.selected);
        plan.retire = expected
            .units
            .iter()
            .filter(|u| !original.units.contains(u))
            .map(|u| u.label.clone())
            .collect();
        plan.units = original
            .units
            .into_iter()
            .filter(|u| !expected.units.contains(u))
            .collect();
        for unit in &mut plan.units {
            unit.contents = format!("redacted sha256 {}", digest(&unit.contents)?);
            if let Some(timer) = &mut unit.timer {
                *timer = format!("redacted sha256 {}", digest(timer)?);
            }
            if let Some(job) = unit.observed.take() {
                plan.environment_keys
                    .insert(unit.id.clone(), job.program.env.into_keys().collect());
            }
        }
        Ok(())
    }

    // The success ajob recorded for each migrated job, manual runs included,
    // since both runners record the covered fire at admission. Once a
    // rollback has started, the journaled result is final, so recovery after
    // an interrupted write restores the same bytes.
    fn carry(&self, change: &Change) -> Result<BTreeMap<String, Carried>> {
        let Some(migration) = &change.migration else {
            return Ok(BTreeMap::new());
        };
        // Never restore original legacy state that the runner could not read.
        for id in migration.ids() {
            migration.original_pair(id)?;
        }
        if let Some(carried) = &change.carried {
            return Ok(carried.clone());
        }
        // An unapplied change admitted no run (check_recovery blocks them), so
        // recovery from a failed activation restores the original unchanged.
        if !change.applied {
            return Ok(BTreeMap::new());
        }
        let states = self.states()?;
        let seeded: States = serde_json::from_str(&change.initial_state)?;
        let ledger = self.ledger()?;
        let mut carried = BTreeMap::new();
        for id in migration.ids() {
            let lost = |what: &str| {
                anyhow::anyhow!(
                    "Rollback blocked for {id}. ajob's recorded job state {what}, so it may have been lost or reset and cannot prove which fire the job last completed. Nothing changed. Restore .ajob/state.json from the latest copy, or review it against the job's receipts, before retrying."
                )
            };
            // Import always writes an entry for each migrated job.
            let Some(local) = states.get(id) else {
                return Err(lost("has no entry for this job"));
            };
            let pair = |s: &crate::runner::RunState| (s.last_success_fire_at, s.last_success_at);
            // Every receipt that reached record() since import moved last_run_at.
            let last_recorded = ledger
                .rows(id)
                .iter()
                .filter(|r| {
                    r.ledger_recorded
                        && (r.executed() || r.process_outcome == crate::runner::Outcome::Deferred)
                        // A journal from before prepared_at compares every recorded run.
                        && change.prepared_at.is_none_or(|at| r.admitted_at >= at)
                })
                .filter_map(|r| r.finished_at)
                .max();
            match last_recorded {
                Some(finished) if local.last_run_at.is_none_or(|run| run < finished) => {
                    return Err(lost("is older than its newest recorded run"));
                }
                // With no run since import nothing may change the seeded pair.
                // After a run, record() may legitimately write a lower pair.
                None if seeded.get(id).is_some_and(|seed| pair(local) != pair(seed)) => {
                    return Err(lost("differs from the state written at import"));
                }
                _ => {}
            }
            // The newest settled success still in the ledger must agree with
            // the local state, which a lost or reset state file would not.
            let receipt = ledger
                .rows(id)
                .iter()
                .filter(|r| r.ok() && r.ledger_recorded)
                .filter_map(|r| {
                    let (fire, at) = r.scheduled_fire_at.zip(r.finished_at)?;
                    (at >= fire).then_some(Carried { fire, at })
                })
                .max();
            // Once runs since import have been evicted, a success that a lost
            // state file dropped leaves no trace. A pair still equal to the
            // seed (or empty) is then ambiguous, so refuse rather than guess.
            let rows = ledger.rows(id);
            let evicted = rows.len() >= crate::runner::HISTORY_LIMIT
                && rows
                    .first()
                    .is_some_and(|r| r.admitted_at >= change.prepared_at.unwrap_or(0));
            if evicted
                && (pair(local) == (None, None)
                    || seeded.get(id).is_some_and(|seed| pair(local) == pair(seed)))
            {
                bail!(
                    "Rollback blocked for {id}. Its receipt history since import is full, so ajob cannot prove no success was lost from its recorded job state. Nothing changed. Run {id} once successfully, then retry rollback."
                );
            }
            let local = pair(local);
            let coherent = match local {
                (Some(fire), Some(at)) if at >= fire => Some(Carried { fire, at }),
                _ => None,
            };
            if let Some(receipt) = receipt
                && coherent.is_none_or(|c| c < receipt)
                && migration.would_carry(id, receipt)?
            {
                bail!(
                    "Rollback blocked for {id}. A receipt shows a success covering fire {} that ajob's recorded job state does not match, so the state may have been lost or reset. Nothing changed. Review .ajob/state.json and the job's receipts before retrying.",
                    receipt.fire
                );
            }
            let pair = local;
            if pair == (None, None) || pair == migration.original_pair(id)? {
                continue;
            }
            match pair {
                (Some(fire), Some(at)) if at >= fire => {
                    carried.insert(id.clone(), Carried { fire, at });
                }
                (fire, at) => bail!(
                    "Rollback blocked for {id}. ajob recorded an incomplete or inconsistent success (covered fire {}, completed at {}), so it cannot prove which fire it covers. Nothing changed. Review .ajob/state.json and the job's receipts before retrying.",
                    fire.map_or("missing".into(), |v| v.to_string()),
                    at.map_or("missing".into(), |v| v.to_string()),
                ),
            }
        }
        Ok(carried)
    }

    fn rollback(&self, history: &mut Vec<Change>) -> Result<()> {
        let carried = self.carry(history.last().unwrap())?;
        let change = history.last_mut().unwrap();
        if let Some(migration) = &change.migration {
            migration.carries(&carried)?;
        }
        change.carried = Some(carried);
        change.applied = false;
        self.save(RECOVERY, history)?;
        let change = history.pop().unwrap();
        let mut current: Scheduler =
            serde_json::from_str(&self.read(SCHEDULER)?.context("scheduler missing")?)?;
        let original: Scheduler = serde_json::from_str(&change.before)?;
        current
            .units
            .retain(|u| u.owner != Owner::Ajob || original.units.contains(u));
        self.save(SCHEDULER, &current)?;
        if self.read(STATE)?.as_ref() == Some(&change.initial_state) {
            self.restore(STATE, change.prior_state.as_deref())?;
        }
        if let Some(migration) = &change.migration {
            migration.restore(self, &change.carried.unwrap_or_default())?;
        }
        current.units = original.units;
        self.save(SCHEDULER, &current)?;
        self.save(RECOVERY, history)
    }
}

impl Snapshot {
    fn declarations_hash(&self) -> Result<String> {
        digest(&(&self.files.jobs, &self.files.maru))
    }

    fn prepare(&mut self, plan: &Plan, agent: bool, prior_state: Option<String>) -> Result<Change> {
        let mut states: States = prior_state
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?
            .unwrap_or_default();
        let migration = if plan.action == Action::Import {
            Some(self.migration(&plan.selected)?)
        } else {
            None
        };
        for id in &plan.selected {
            if migration.is_some() {
                let seed = self.evidence[id]
                    .checked_state()
                    .map_err(anyhow::Error::msg)?
                    .run;
                match states.get_mut(id) {
                    Some(current) => current.merge_legacy(seed),
                    None => {
                        states.insert(id.clone(), seed);
                    }
                }
            } else {
                states.entry(id.clone()).or_insert_with(|| RunState {
                    install_baseline_at: Some(now()),
                    ..RunState::default()
                });
            }
        }
        self.scheduler
            .units
            .retain(|u| !plan.retire.contains(&u.label));
        let retired = serde_json::to_string_pretty(&self.scheduler)?;
        for unit in &plan.units {
            if !self.scheduler.units.contains(unit) {
                self.scheduler.units.push(unit.clone());
            }
        }
        self.scheduler.validate()?;
        let after = serde_json::to_string_pretty(&self.scheduler)?;
        Ok(Change {
            before: self.files.scheduler.clone(),
            declarations: self.declarations_hash()?,
            migration,
            retired,
            after,
            prior_state,
            initial_state: serde_json::to_string_pretty(&states)?,
            carried: None,
            prepared_at: Some(now()),
            selected: plan.selected.clone(),
            applied: false,
            fingerprint: plan.fingerprint.clone(),
            agent,
        })
    }
}

#[cfg(test)]
mod tests;
