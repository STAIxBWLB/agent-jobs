use crate::{
    Workspace, digest,
    legacy::{Carried, MANUAL_RECOVERY, Migration},
    model::*,
    runner::{RunState, STATE, States, now},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const RECOVERY: &str = ".ajob/recovery.json";
// A moved unit is not registered for a moment. A calendar fire in that moment
// would be lost, or cut short just after it started.
const FIRED: u64 = 30;
const FIRES: u64 = 60;
const MOVE_FIRST: &str = "registrations name one Suite version, run install without --id first";

#[derive(Debug, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Import,
    Install,
    Start,
    Rollback,
}

#[derive(Serialize)]
pub struct Plan {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<Backend>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub registrations: BTreeMap<String, Observation>,
    pub action: Action,
    pub selected: Vec<String>,
    pub excluded: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub warnings: BTreeMap<String, Vec<String>>,
    pub units: Vec<Unit>,
    /// For the rollback of an interrupted change, every label that the change
    /// had started on, also one that it had not removed yet.
    pub retire: Vec<String>,
    /// Registered IDs that move from the executable of this Suite version to
    /// the launcher. Their labels are in `retire` and in `units`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub moves: BTreeMap<String, String>,
    pub environment_keys: BTreeMap<String, Vec<String>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub steps: BTreeMap<String, Vec<StepPlan>>,
    pub fingerprint: String,
    pub applied: bool,
    pub declaration_hash: Option<String>,
    /// Rollback only: the scheduled fire ajob completed that the restored
    /// legacy state records, so the legacy runner skips that same fire.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub carried_success: BTreeMap<String, u64>,
}

impl Plan {
    /// Names what this job does when it is registered again.
    fn warn_restart(&mut self, job: &Job) {
        if let Some(warning) = restart_warning(&job.schedule) {
            let warnings = self.warnings.entry(job.id.clone()).or_default();
            warnings.push(warning.into());
        }
    }
}

// Project only displayable fields. Environment values, arguments and
// secret references are still bound by the declaration hash.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StepPlan {
    id: String,
    program: ProgramPlan,
    on_failure: OnFailure,
    timeout_seconds: Option<u64>,
    skip_unchanged: Option<SkipUnchanged>,
    cooldown: Option<Cooldown>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProgramPlan {
    command: String,
    environment_keys: Vec<String>,
}

fn keys(program: &Program) -> impl Iterator<Item = String> + '_ {
    program.env.keys().chain(program.secret_env.keys()).cloned()
}

impl From<&Step> for StepPlan {
    fn from(step: &Step) -> Self {
        Self {
            id: step.id.clone(),
            program: ProgramPlan {
                command: step.program.command.clone(),
                environment_keys: keys(&step.program).collect(),
            },
            on_failure: step.on_failure,
            timeout_seconds: step.timeout_seconds,
            skip_unchanged: step.skip_unchanged.clone(),
            cooldown: step.cooldown.clone(),
        }
    }
}

// A migration also journals both legacy flags and the projected declarations.
#[derive(Serialize, Deserialize)]
struct Change {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    live: Option<Live>,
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
    // Success evidence per migrated job since this import. None marks a
    // journal written before this record existed.
    #[serde(default)]
    evidence: Option<BTreeMap<String, ImportEvidence>>,
}

// A prefix is journaled before each registration. Never remove a later
// unit whose registration was not even attempted.
#[derive(Serialize, Deserialize)]
struct Live {
    backend: Backend,
    paths: BTreeMap<String, Vec<std::path::PathBuf>>,
    // The paths of units that replace a registration with the same label. They
    // are not in `paths`, so that ajob 0.5.0 and older refuse this journal. They
    // would remove the new unit without registering the old one again.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    replaced: BTreeMap<String, Vec<std::path::PathBuf>>,
    attempted: usize,
}

impl Change {
    fn original(&self) -> Result<Scheduler> {
        if self.before.is_empty() && self.live.is_some() {
            return Ok(Scheduler {
                backend: self.live.as_ref().map(|l| l.backend),
                ..Scheduler::default()
            });
        }
        Ok(serde_json::from_str(&self.before)?)
    }

    fn additions(&self) -> Result<Vec<Unit>> {
        let original = self.original()?;
        let after: Scheduler = serde_json::from_str(&self.after)?;
        after.validate()?;
        let live = self.live.as_ref().context("missing live journal")?;
        let added: Vec<_> = after
            .units
            .into_iter()
            .filter(|u| !original.units.contains(u))
            .collect();
        ensure!(
            after.backend == Some(live.backend)
                && original.backend == after.backend
                && self.migration.is_none()
                && added.len() == live.paths.len() + live.replaced.len()
                && added
                    .iter()
                    .all(|u| if live.replaced.contains_key(&u.label) {
                        original.replaced(u).is_some()
                    } else {
                        live.paths.contains_key(&u.label)
                    })
                && live.attempted <= added.len()
                && (!self.applied || live.attempted == added.len()),
            "inconsistent live recovery journal"
        );
        Ok(added)
    }
}

/// The registration on the host while `new` replaces `old`, which share their
/// files. Only a file that `old` did not write means that `new` is there.
fn standing<'a>(
    host: &dyn Host,
    new: &'a Unit,
    old: Option<&'a Unit>,
) -> Result<(&'a Unit, Observation)> {
    if let Some(old) = old {
        let observed = host.observe(old)?;
        if !observed.files.values().any(|v| *v == Some(false)) {
            return Ok((old, observed));
        }
    }
    Ok((new, host.observe(new)?))
}

/// Refuse to replace the registration of this job while that could lose a fire.
/// A run that fired after `since` may still wait for the workspace lock that
/// this change holds. `check_time` ends a move before any later fire.
// ponytail: a rollback, also one after a failure, checks at most when it starts.
// If it ends more than FIRES after the change began, it can lose a fire. Shorten
// the lock if workspaces get that many jobs. The recovery of a fire that was
// missed before is not protected: the next fire can come before a new guard.
fn check_window(host: &dyn Host, unit: &Unit, job: &Job, since: u64) -> Result<()> {
    // Its rules for a time zone can be newer than the ones built into ajob. A
    // timer that was stopped by hand does not fire, and has no next time.
    if host.observe(unit)?.active
        && let Some(fire) = host.next_fire(unit)?
    {
        ensure!(
            !fires_soon(fire, now()),
            "{} fires within {FIRES} seconds by its timer. Retry later.",
            job.id
        );
    }
    // ponytail: assumes that the scheduler uses the time zone of the system. Ask
    // the scheduler if one is found that does not.
    ensure!(
        job.schedule.time_zone.is_some()
            || std::env::var_os("TZ")
                .is_none_or(|tz| names_zone(&tz, std::fs::read_link("/etc/localtime").ok())),
        "{} has no timeZone, and TZ is not known to be the time zone of this system, so its timer may fire at other times than ajob computes. Retry without TZ.",
        job.id
    );
    ensure!(
        job.schedule
            .fire(now() + FIRES)
            .is_none_or(|fire| fire + FIRED < since),
        "{} fired less than {FIRED} seconds ago or fires within {FIRES} seconds. Retry later.",
        job.id
    );
    Ok(())
}

/// Both are whole seconds, rounded down, so up to one second more can be gone.
fn fires_soon(fire: u64, now: u64) -> bool {
    fire <= now + FIRES
}

/// Whether `tz` is the name of the zone that the system links to.
fn names_zone(tz: &std::ffi::OsStr, link: Option<std::path::PathBuf>) -> bool {
    let (Some(tz), Some(link)) = (
        tz.to_str(),
        link.as_deref().and_then(std::path::Path::to_str),
    ) else {
        return false;
    };
    link.split_once("/zoneinfo/")
        .is_some_and(|(_, name)| name == tz.trim_start_matches(':'))
}

/// Stop a move that takes so long that a fire could come due under its lock.
fn check_time(since: u64) -> Result<()> {
    ensure!(
        now() < since + FIRES,
        "the move took more than {FIRES} seconds. Retry later. If it never fits, roll the jobs back with the ajob version that installed them and install them again."
    );
    Ok(())
}

/// What registering this job again does besides keeping its calendar.
fn restart_warning(schedule: &Schedule) -> Option<&'static str> {
    if schedule.recovery_mode != Mode::Repeat {
        return schedule.run_at_load.then_some(
            "an uncovered fire can start when it is registered again, without the recovery interval",
        );
    }
    match (schedule.run_at_load, schedule.recovery_interval_seconds > 0) {
        (true, true) => Some(
            "starts at most once when it is registered again, as at login, and its recovery interval starts again",
        ),
        (true, false) => Some("starts at most once when it is registered again, as at login"),
        (false, true) => Some("its recovery interval starts again when it is registered again"),
        (false, false) => None,
    }
}

impl Live {
    fn inspect(&self, host: &dyn Host, unit: &Unit) -> Result<Observation> {
        let observed = host.observe(unit)?;
        ensure!(
            self.paths
                .get(&unit.label)
                .or_else(|| self.replaced.get(&unit.label))
                .is_some_and(|paths| paths.iter().eq(observed.files.keys())),
            "registration paths changed for {}",
            unit.label
        );
        Ok(observed)
    }
}

const EVIDENCE_VERSION: u32 = 1;

/// A success pair exactly as record() writes it to the job state.
#[derive(Serialize, Deserialize, Clone, Copy, Default, PartialEq, Eq, Debug)]
struct Pair {
    fire: Option<u64>,
    at: Option<u64>,
}

impl Pair {
    fn of(state: &RunState) -> Self {
        Self {
            fire: state.last_success_fire_at,
            at: state.last_success_at,
        }
    }

    fn coherent(self) -> Option<Carried> {
        let (fire, at) = self.fire.zip(self.at)?;
        (at >= fire).then_some(Carried { fire, at })
    }
}

/// Success evidence for one job of one import, bound to its installed
/// revision. Only a successful run changes it. `last` mirrors the pair the
/// latest success wrote to the job state, `best` keeps the strongest coherent
/// pair of a run with the installed revision. Both None: no success yet.
#[derive(Serialize, Deserialize, Clone)]
struct ImportEvidence {
    version: u32,
    revision: String,
    // Explicit null means no success. A missing field is an incomplete record.
    #[serde(deserialize_with = "Option::deserialize")]
    best: Option<Carried>,
    #[serde(deserialize_with = "Option::deserialize")]
    last: Option<Pair>,
}

impl Workspace {
    fn history(&self) -> Result<Vec<Change>> {
        Ok(self
            .read(RECOVERY)?
            .map(|s| serde_json::from_str(&s))
            .transpose()
            .map_err(|_| anyhow::anyhow!("Invalid recovery journal. {MANUAL_RECOVERY}"))?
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

    /// When each imported job last succeeded under its legacy owner. The state
    /// here does not say so: its success pair is ordered by the covered fire.
    /// An import also takes a success that only a legacy receipt proves. The
    /// journal has no copy of that, but the receipt stays while ajob owns the job.
    pub(crate) fn imported_successes(
        &self,
        evidence: &BTreeMap<String, crate::legacy::Evidence>,
    ) -> Result<BTreeMap<String, u64>> {
        let history = self.history()?;
        let mut successes = BTreeMap::new();
        for migration in history.iter().filter_map(|c| c.migration.as_ref()) {
            for id in migration.ids() {
                // Rollback reports an original state that cannot be read.
                let at = migration.original_pair(id).ok().and_then(|(_, at)| {
                    at.or_else(|| {
                        let state = evidence.get(id)?.checked_state().ok()?;
                        state.run.last_success_at
                    })
                });
                match at {
                    Some(at) => successes.insert(id.clone(), at),
                    None => successes.remove(id),
                };
            }
        }
        Ok(successes)
    }

    /// The journal holds a change, finished or not.
    pub(crate) fn changed(&self) -> Result<bool> {
        Ok(!self.history()?.is_empty())
    }

    pub(crate) fn check_recovery(&self) -> Result<()> {
        ensure!(
            self.history()?.last().is_none_or(|c| c.applied),
            "unfinished change, review rollback first"
        );
        Ok(())
    }

    /// The first live change stopped before it wrote an inventory. Nothing can
    /// be reported then, but this renderer can still roll the change back.
    pub fn first_change_unfinished(&self, renderer: &impl Renderer) -> bool {
        let backend = renderer.host().map(Host::backend);
        let stopped = |change: &Change| {
            !change.applied
                && change.before.is_empty()
                && change.live.as_ref().map(|live| live.backend) == backend
        };
        backend.is_some()
            && matches!(self.read(SCHEDULER), Ok(None))
            && self
                .history()
                .is_ok_and(|all| all.last().is_some_and(stopped))
    }

    pub fn change(
        &self,
        renderer: &impl Renderer,
        action: Action,
        ids: &[String],
        confirm: Option<&str>,
        agent: bool,
    ) -> Result<Plan> {
        // The caller has just taken the lock. Later fires wait for it.
        let since = now();
        let mut history = self.history()?;
        let (mut state, mut plan) = self.assess(renderer, action, ids, agent, &history, since)?;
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
            let (fresh_state, fresh) =
                self.assess(renderer, action, ids, agent, &history, since)?;
            ensure!(
                fresh.fingerprint == plan.fingerprint,
                "legacy evidence changed after preview, preview again"
            );
            (state, plan) = (fresh_state, fresh);
        }
        if action == Action::Rollback {
            self.rollback(&mut history, renderer.host())?;
        } else {
            let change = state.prepare(&plan, agent, self.read(STATE)?)?;
            history.push(change);
            self.save(RECOVERY, &history)?;
            let in_time = || match plan.moves.is_empty() {
                true => Ok(()),
                false => check_time(since),
            };
            let activation = self
                .activate(&state, &mut history, renderer.host(), since)
                .and_then(|()| {
                    // A late move is never marked as complete, in case ajob stops here.
                    in_time()?;
                    history.last_mut().unwrap().applied = true;
                    self.save(RECOVERY, &history)?;
                    // This write counts too. A fire can wait for the lock until here.
                    // ponytail: a stop during this write can leave a late move
                    // complete. Its registrations are whole, and a write cannot
                    // record its own end. Nothing to upgrade unless that changes.
                    in_time()
                });
            if let Err(error) = activation {
                self.rollback(&mut history, renderer.host())
                    .with_context(|| format!("activation failed ({error:#}), review rollback"))?;
                return Err(error).context("activation failed, restored previous state");
            }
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
        since: u64,
    ) -> Result<(Snapshot, Plan)> {
        let host = renderer.host();
        let backend = host.map(Host::backend);
        ensure!(
            backend.is_none() || action != Action::Import,
            "live import is unsupported"
        );
        if let Some(last) = history.last() {
            ensure!(
                last.live.as_ref().map(|l| l.backend) == backend,
                "rollback journal requires the original mode and scheduler"
            );
        }
        let mut plan = Plan {
            backend,
            registrations: BTreeMap::new(),
            action,
            declaration_hash: None,
            selected: vec![],
            excluded: BTreeMap::new(),
            warnings: BTreeMap::new(),
            units: vec![],
            environment_keys: BTreeMap::new(),
            retire: vec![],
            moves: BTreeMap::new(),
            steps: BTreeMap::new(),
            fingerprint: String::new(),
            applied: false,
            carried_success: BTreeMap::new(),
        };
        let first = history.is_empty() && matches!(action, Action::Install | Action::Start)
            || history
                .last()
                .is_some_and(|c| !c.applied && c.before.is_empty());
        let state = self.snapshot_for(backend.filter(|_| first).map(|backend| Scheduler {
            backend: Some(backend),
            ..Scheduler::default()
        }))?;
        state.scheduler.check_mode(renderer)?;
        ensure!(
            action != Action::Import || !state.invalid_legacy,
            "invalid or unreadable schema 2 manifest"
        );
        if action == Action::Rollback {
            if let Some(change) = history.last() {
                self.review_restore(&state, change, &mut plan)?;
                let original = change.original()?;
                let after: Scheduler = serde_json::from_str(&change.after)?;
                for old in after.units.iter().filter_map(|u| original.replaced(u)) {
                    // A live rollback names only what it registers again, below.
                    if let Some(job) = state.job_of(old).filter(|_| host.is_none()) {
                        plan.warn_restart(job);
                    }
                    let pinned = renderer.pinned(self.root(), state.job_of(old), old)?;
                    // An interrupted move always restores what it found.
                    let Some(pinned) = pinned else {
                        ensure!(
                            !change.applied,
                            "Rollback blocked. This ajob cannot check the registrations that it restores. Use the ajob that Agent Suite installed."
                        );
                        continue;
                    };
                    // The install makes the old version current, so a second
                    // one has to bring this version back.
                    ensure!(
                        pinned.present || !change.applied,
                        "Rollback blocked. It restores registrations that run ajob {version}, which is gone. Run: asuite install ajob --version {version} && asuite install ajob --version {this}\nThen preview rollback again.",
                        version = pinned.version,
                        this = env!("CARGO_PKG_VERSION")
                    );
                    plan.moves.insert(old.id.clone(), pinned.version);
                }
                if change.applied && !plan.moves.is_empty() {
                    self.check_moves(renderer, &state, since)?;
                }
                if let (Some(host), Some(live)) = (host, &change.live) {
                    // The IDs that were replaced and have to be put back.
                    let mut back = BTreeSet::new();
                    for unit in change.additions()?.into_iter().take(live.attempted) {
                        let old = original.replaced(&unit);
                        // A copied workspace must not remove another workspace's units.
                        let job = if unit.guard {
                            None
                        } else {
                            Some(state.jobs.get(&unit.id).context("missing live job")?)
                        };
                        ensure!(
                            renderer.render(self.root(), job)?.label == unit.label,
                            "registration belongs to a different workspace"
                        );
                        let observed = live.inspect(host, &unit)?;
                        let (standing, found) = standing(host, &unit, old)?;
                        found.check_removal(standing, host)?;
                        let restored = old == Some(standing) && found.loaded();
                        if old.is_some() && !restored {
                            back.insert(unit.id.clone());
                            if let Some(job) = job {
                                plan.warn_restart(job);
                            }
                        }
                        plan.registrations.insert(unit.label, observed);
                    }
                    plan.retire
                        .retain(|label| plan.registrations.contains_key(label));
                    plan.moves.retain(|id, _| back.contains(id));
                    plan.units.retain(|unit| back.contains(&unit.id));
                }
            }
        } else {
            self.check_recovery()?;
            self.preview(renderer, &state, ids, &mut plan)?;
            if !plan.moves.is_empty() {
                self.check_moves(renderer, &state, since)?;
            }
            if let Some(host) = host {
                for unit in &plan.units {
                    let observed = host.observe(unit)?;
                    if let Some(old) = state.scheduler.replaced(unit) {
                        ensure!(
                            host.observe(old)?.loaded(),
                            "registration drift for {}, review doctor",
                            unit.label
                        );
                    } else {
                        ensure!(
                            observed.absent(),
                            "foreign file or loaded label for {}",
                            unit.label
                        );
                    }
                    plan.registrations.insert(unit.label.clone(), observed);
                }
                if !plan.units.is_empty() {
                    if let Some(guard) = state.scheduler.for_id("guard").first() {
                        ensure!(host.observe(guard)?.loaded(), "workspace guard drift");
                    }
                    if let Some(message) = host.warning() {
                        plan.warnings
                            .entry("workspace".into())
                            .or_default()
                            .push(message);
                    }
                }
            }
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

    /// Moving replaces registrations in place. Refuse while that could stop a
    /// run or lose a fire. The guard may be running any of the jobs.
    fn check_moves(&self, renderer: &impl Renderer, state: &Snapshot, since: u64) -> Result<()> {
        // A run without its executable cannot record that it ended, so judge
        // a copy. The stored receipts stay as they are.
        let ledger = state.ledger.reconciled();
        for unit in &state.scheduler.units {
            let Some(job) = state.job_of(unit).filter(|_| unit.owner == Owner::Ajob) else {
                continue;
            };
            if let Some(row) = ledger.change_blocker(&job.id) {
                let guidance = row.missing_child_guidance().unwrap_or(
                    "Check the active run and job logs. Retry once the run has settled.",
                );
                bail!("Change blocked for {}. {guidance}", job.id);
            }
            // Only a manual run settles the rest, and it needs a registration
            // that works.
            ensure!(
                !ledger.interrupted(&job.id)
                    || !state
                        .registration(renderer, self.root(), Some(job))?
                        .works(),
                "Change blocked for {id}. An interrupted run is not settled. Check the job logs and run {id} once, then retry.",
                id = job.id
            );
            if let Some(host) = renderer.host() {
                check_window(host, unit, job, since)?;
            }
        }
        Ok(())
    }

    /// Plan replacing every registration that names the executable of one Suite
    /// version. Returns false if there is none, and then plans nothing. A
    /// workspace never gets a mix of both kinds, because nothing else is
    /// installed until the move is done.
    fn preview_moves(
        &self,
        renderer: &impl Renderer,
        state: &Snapshot,
        ids: &[String],
        plan: &mut Plan,
    ) -> Result<bool> {
        let mut moves = BTreeMap::new();
        let mut units = Vec::new();
        let mut moved = Vec::new();
        let mut differ = Vec::new();
        for unit in &state.scheduler.units {
            if unit.owner != Owner::Ajob {
                continue;
            }
            let job = state.job_of(unit);
            let registration = if job.is_none() && !unit.guard {
                Registration::Differs
            } else {
                // A job that this scheduler cannot register differs. It must
                // not stop a change that leaves it alone.
                state
                    .registration(renderer, self.root(), job)
                    .unwrap_or(Registration::Differs)
            };
            match registration {
                _ if job.is_some_and(|job| state.hold(job).is_some()) => differ.push(&*unit.id),
                Registration::Current => {}
                Registration::Differs => differ.push(&unit.id),
                Registration::Pinned(pinned) => {
                    moves.insert(unit.id.clone(), pinned.version);
                    units.push(renderer.render(self.root(), job)?);
                    moved.extend(job);
                }
            }
        }
        if moves.is_empty() {
            return Ok(false);
        }
        let blocked = if plan.action != Action::Install || !ids.is_empty() {
            Some(MOVE_FIRST.to_owned())
        } else if !differ.is_empty() {
            Some(format!(
                "cannot move registrations while these differ: {}. Review doctor",
                differ.join(", ")
            ))
        } else {
            None
        };
        for id in state.ids().into_iter().chain(ids.iter().cloned()) {
            if blocked.is_none() && moves.contains_key(&id) {
                plan.selected.push(id);
            } else {
                let reason = blocked.as_deref().unwrap_or("registrations move first");
                plan.excluded.insert(id, reason.into());
            }
        }
        if blocked.is_some() {
            return Ok(true);
        }
        for job in moved {
            self.describe(job, plan)?;
            plan.warn_restart(job);
        }
        // The guard recovers what the jobs miss, so its turn is last.
        units.sort_by_key(|unit| unit.guard);
        plan.retire = units.iter().map(|unit| unit.label.clone()).collect();
        plan.units = units;
        plan.moves = moves;
        Ok(true)
    }

    /// Check a selected job and add what its preview shows.
    fn describe(&self, job: &Job, plan: &mut Plan) -> Result<()> {
        let id = &job.id;
        let mut names: Vec<_> = job.programs().flat_map(keys).collect();
        if let Some(steps) = &job.steps {
            for step in steps {
                if let Some(skip) = &step.skip_unchanged {
                    crate::runner::inputs::check_links(self.root(), &skip.paths)
                        .with_context(|| format!("job {id}: step {}", step.id))?;
                }
            }
            plan.steps
                .insert(id.clone(), steps.iter().map(StepPlan::from).collect());
            names.sort();
            names.dedup();
        }
        plan.environment_keys.insert(id.clone(), names);
        for (tool, needed) in [
            ("dot", job.heavy == Some(true)),
            ("asuite", job.programs().any(|p| !p.secret_env.is_empty())),
        ] {
            if needed && crate::child::tool_path(tool, true).is_err() {
                plan.warnings
                    .entry(id.clone())
                    .or_default()
                    .push(format!("{tool} not found in scheduler search paths"));
            }
        }
        Ok(())
    }

    fn preview(
        &self,
        renderer: &impl Renderer,
        state: &Snapshot,
        ids: &[String],
        plan: &mut Plan,
    ) -> Result<()> {
        if self.preview_moves(renderer, state, ids, plan)? {
            return Ok(());
        }
        let guard = renderer.render(self.root(), None)?;
        let existing = state.scheduler.for_id("guard");
        let guard_missing = existing.is_empty();
        let guard_drift = !guard_missing && existing != [&guard];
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
                    plan.excluded.insert(id, reason.into());
                }
                Ok(job) => {
                    let mut replacement = job.clone();
                    if plan.action == Action::Import {
                        replacement.enabled = true;
                    }
                    let unit = match renderer.render(self.root(), Some(&replacement)) {
                        Ok(unit) => unit,
                        Err(error) if ids.is_empty() => {
                            plan.excluded.insert(id, error.to_string());
                            continue;
                        }
                        Err(error) => bail!("cannot render job {id}: {error}"),
                    };
                    let prior = state.scheduler.for_id(&id);
                    if prior == [&unit] && !guard_missing {
                        plan.excluded.insert(id, "already active".into());
                        continue;
                    }
                    if prior.iter().any(|u| u.owner == Owner::Ajob && *u != &unit) {
                        plan.excluded.insert(
                            id,
                            "replacement differs. If edited, restore the installed declaration, roll back, then edit and reinstall.".into(),
                        );
                        continue;
                    }
                    self.describe(job, plan)?;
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

    fn activate(
        &self,
        state: &Snapshot,
        history: &mut [Change],
        host: Option<&dyn Host>,
        since: u64,
    ) -> Result<()> {
        if let Some(host) = host {
            let i = history.len() - 1;
            let units = history[i].additions()?;
            let original = history[i].original()?;
            for (index, unit) in units.iter().enumerate() {
                let live = history[i].live.as_mut().unwrap();
                let observed = live.inspect(host, unit)?;
                let old = original.replaced(unit);
                let ready = match old {
                    Some(old) => host.observe(old)?.loaded(),
                    None => observed.absent(),
                };
                ensure!(ready, "registration changed for {}", unit.label);
                if old.is_some() {
                    check_time(since)?;
                }
                live.attempted = index + 1;
                self.save(RECOVERY, &history)?;
                if let Some(old) = old {
                    host.remove(old)?;
                    ensure!(
                        host.observe(unit)?.absent(),
                        "{} is still registered",
                        unit.label
                    );
                }
                host.register(unit)?;
                ensure!(
                    host.observe(unit)?.loaded(),
                    "{} was not loaded",
                    unit.label
                );
            }
        }
        let change = history.last().unwrap();
        if host.is_none() {
            self.write(SCHEDULER, change.retired.as_bytes())?;
        }
        if let Some(migration) = &change.migration {
            migration.publish(self)?;
        }
        self.write(STATE, change.initial_state.as_bytes())?;
        if state
            .scheduler
            .fail_activation
            .as_ref()
            .is_some_and(|id| change.selected.contains(id) || id == "guard")
        {
            bail!("simulated scheduler refused activation");
        }
        self.write(SCHEDULER, change.after.as_bytes())
    }

    // The legacy import boundary: an import rolls back only with a complete,
    // valid success record. Checked before every other rollback decision,
    // including the unapplied and journaled-carry shortcuts.
    fn check_evidence(&self, change: &Change) -> Result<()> {
        let Some(migration) = &change.migration else {
            return Ok(());
        };
        let Some(evidence) = &change.evidence else {
            bail!(
                "Rollback blocked. This import was journaled before ajob recorded success evidence, so ajob cannot prove that a completed fire would not run again. {MANUAL_RECOVERY}"
            );
        };
        let invalid = |what: String| {
            anyhow::anyhow!(
                "Rollback blocked. The success evidence in the rollback journal is invalid: {what}. {MANUAL_RECOVERY}"
            )
        };
        if !evidence.keys().eq(migration.ids()) || !evidence.keys().eq(&change.selected) {
            return Err(invalid(
                "it does not cover exactly the migrated jobs".into(),
            ));
        }
        let installed = migration.installed_jobs()?;
        for (id, record) in evidence {
            if record.version != EVIDENCE_VERSION {
                return Err(invalid(format!(
                    "{id} uses unsupported version {}",
                    record.version
                )));
            }
            let job = installed.get(id).ok_or_else(|| {
                invalid(format!("{id} is missing from the installed declarations"))
            })?;
            if record.revision != digest(job)? {
                return Err(invalid(format!(
                    "{id} is not bound to its installed revision"
                )));
            }
            if let Some(best) = record.best
                && (best.at < best.fire || record.last.is_none())
            {
                return Err(invalid(format!(
                    "{id} has an inconsistent strongest success"
                )));
            }
            if let Some(last) = record.last
                && last
                    .coherent()
                    .is_none_or(|last| record.best.is_none_or(|best| best < last))
            {
                return Err(invalid(format!(
                    "the latest success for {id} cannot be tied to the installed job or has inconsistent times"
                )));
            }
        }
        // rollback() writes every best pair and clears applied in the same write.
        // An interrupted activation has neither a decision nor any runs.
        if let Some(carried) = &change.carried {
            let best = evidence
                .iter()
                .filter_map(|(id, record)| record.best.as_ref().map(|pair| (id, pair)));
            if change.applied || !carried.iter().eq(best) {
                return Err(invalid(
                    "the journaled decision differs from the recorded successes or rollback phase"
                        .into(),
                ));
            }
        } else if !change.applied && evidence.values().any(|record| record.best.is_some()) {
            return Err(invalid(
                "an unapplied import has a success but no rollback decision".into(),
            ));
        }
        Ok(())
    }

    fn review_restore(&self, state: &Snapshot, change: &Change, plan: &mut Plan) -> Result<()> {
        self.check_evidence(change)?;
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
        let original = change.original()?;
        let retired: Scheduler = serde_json::from_str(&change.retired)?;
        let expected: Scheduler = serde_json::from_str(&change.after)?;
        ensure!(
            state.scheduler.units == expected.units
                || (!change.applied
                    && (state.scheduler.units == original.units
                        || state.scheduler.units == retired.units)),
            "registrations changed, reconcile before rollback"
        );
        // An interrupted change admits no run that could record the end of one.
        let reconciled = (!change.applied).then(|| state.ledger.reconciled());
        let ledger = reconciled.as_ref().unwrap_or(&state.ledger);
        for id in &change.selected {
            if let Some(row) = ledger.change_blocker(id) {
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
                plan.environment_keys.insert(
                    unit.id.clone(),
                    job.programs().flat_map(|p| p.env.keys().cloned()).collect(),
                );
            }
        }
        Ok(())
    }

    /// Advance the owning import's evidence for a successful run. Called by
    /// record() under the workspace lock before the job state is written.
    pub(crate) fn record_evidence(&self, id: &str, receipt: &crate::Receipt) -> Result<()> {
        if receipt.exit_code != Some(0) {
            return Ok(());
        }
        let mut history = self.history()?;
        let Some(evidence) = history
            .iter_mut()
            .rev()
            .find(|c| {
                c.migration
                    .as_ref()
                    .is_some_and(|m| m.ids().any(|i| i == id))
            })
            .and_then(|c| c.evidence.as_mut())
            .and_then(|e| e.get_mut(id))
        else {
            return Ok(());
        };
        let pair = Pair {
            fire: receipt.scheduled_fire_at,
            at: receipt.finished_at,
        };
        let mut changed = evidence.last != Some(pair);
        evidence.last = Some(pair);
        if receipt.job_revision == evidence.revision
            && let Some(new) = pair.coherent()
            && evidence.best.is_none_or(|best| best < new)
        {
            evidence.best = Some(new);
            changed = true;
        }
        if changed {
            self.save(RECOVERY, &history)?;
        }
        Ok(())
    }

    // Decide which success each migrated job carries into the restored legacy
    // state. Once a rollback has started, the journaled decision is final, so
    // recovery after an interrupted write restores the same bytes.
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
        let snapshot = self.snapshot()?;
        let mut carried = BTreeMap::new();
        for id in migration.ids() {
            let refuse =
                |what: &str| anyhow::anyhow!("Rollback blocked for {id}. {what} {MANUAL_RECOVERY}");
            let missing =
                || refuse("ajob's job state has no entry for this job, so it may have been lost.");
            let seed = seeded.get(id);
            let seed_pair = seed.map(Pair::of).unwrap_or_default();
            let evidence = change
                .evidence
                .as_ref()
                .and_then(|map| map.get(id))
                .ok_or_else(|| {
                    refuse("The rollback journal has no success evidence for this job.")
                })?;
            let local = states.get(id).ok_or_else(missing)?;
            if Pair::of(local) != evidence.last.unwrap_or(seed_pair) {
                return Err(refuse(
                    "ajob's job state does not match the success evidence recorded since import, so a success may have been lost or the state replaced.",
                ));
            }
            let receipt = ledger
                .rows(id)
                .iter()
                .filter(|r| r.ok() && r.ledger_recorded && r.job_revision == evidence.revision)
                .filter_map(|r| {
                    Pair {
                        fire: r.scheduled_fire_at,
                        at: r.finished_at,
                    }
                    .coherent()
                })
                .max();
            if let Some(receipt) = receipt
                && evidence
                    .best
                    .max(seed_pair.coherent())
                    .is_none_or(|known| known < receipt)
                && migration.would_carry(id, receipt)?
            {
                return Err(refuse(
                    "A recorded receipt shows a stronger success than the evidence recorded since import.",
                ));
            }
            let best = evidence.best;
            if let Some(best) = best {
                carried.insert(id.clone(), best);
            }
            // Success seeded at import from Maru's receipts is not a new
            // success. Restoring the original must not drop the coverage of
            // the most recent due fire while it still matters.
            if let Some(seed) = seed_pair.coherent()
                && best.is_none_or(|best| best < seed)
                && migration.would_carry(id, seed)?
            {
                let job = snapshot.jobs.get(id).ok_or_else(|| {
                    refuse("Its installed declaration is missing, so its schedule cannot be established.")
                })?;
                let due = job.schedule.fire(now()).ok_or_else(|| {
                    refuse("Its most recent due fire cannot be established from the schedule.")
                })?;
                let mut restored = migration.original_state(id)?;
                if let Some(best) = best
                    && migration.would_carry(id, best)?
                {
                    restored.last_success_fire_at = Some(best.fire);
                    restored.last_success_at = Some(best.at);
                }
                let seeded_covers = RunState {
                    last_success_fire_at: Some(seed.fire),
                    last_success_at: Some(seed.at),
                    ..RunState::default()
                }
                .covers(due);
                if seeded_covers && !restored.covers(due) {
                    return Err(refuse(&format!(
                        "Maru's receipts showed a success covering fire {due} that the original Maru state does not record. Restoring it now could let Maru repeat that fire. Retry after the next scheduled fire is due."
                    )));
                }
            }
        }
        Ok(carried)
    }

    fn rollback(&self, history: &mut Vec<Change>, host: Option<&dyn Host>) -> Result<()> {
        let carried = self.carry(history.last().unwrap())?;
        let change = history.last_mut().unwrap();
        if let Some(migration) = &change.migration {
            migration.carries(&carried)?;
        }
        change.carried = Some(carried);
        change.applied = false;
        self.save(RECOVERY, history)?;
        let change = history.pop().unwrap();
        if let Some(live) = &change.live {
            let host = host.context("live rollback requires --live")?;
            let original = change.original()?;
            for unit in change.additions()?.into_iter().take(live.attempted).rev() {
                live.inspect(host, &unit)?;
                let old = original.replaced(&unit);
                let (standing, observed) = standing(host, &unit, old)?;
                if old == Some(standing) && observed.loaded() {
                    continue;
                }
                observed.check_removal(standing, host)?;
                host.remove(standing)?;
                ensure!(
                    host.observe(&unit)?.absent(),
                    "{} is still registered",
                    unit.label
                );
                if let Some(old) = old {
                    host.register(old)?;
                    ensure!(host.observe(old)?.loaded(), "{} was not loaded", unit.label);
                }
            }
            if self.read(STATE)?.as_ref() == Some(&change.initial_state) {
                self.restore(STATE, change.prior_state.as_deref())?;
            }
            self.restore(
                SCHEDULER,
                (!change.before.is_empty()).then_some(&change.before),
            )?;
            return self.save(RECOVERY, history);
        }
        let mut current: Scheduler =
            serde_json::from_str(&self.read(SCHEDULER)?.context("scheduler missing")?)?;
        let original = change.original()?;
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
            } else if plan.moves.is_empty() {
                // A move keeps what the job has done so far.
                states.entry(id.clone()).or_insert_with(|| RunState {
                    install_baseline_at: Some(now()),
                    ..RunState::default()
                });
            }
        }
        let evidence = match &migration {
            Some(_) => {
                let mut map = BTreeMap::new();
                for id in &plan.selected {
                    let mut job = self
                        .legacy
                        .get(id)
                        .context("missing legacy declaration")?
                        .clone();
                    // The installed declaration, as projected into jobs.toml.
                    job.enabled = true;
                    map.insert(
                        id.clone(),
                        ImportEvidence {
                            version: EVIDENCE_VERSION,
                            revision: digest(&job)?,
                            best: None,
                            last: None,
                        },
                    );
                }
                Some(map)
            }
            None => None,
        };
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
        let files = plan
            .registrations
            .iter()
            .map(|(label, o)| (label.clone(), o.files.keys().cloned().collect()))
            .collect();
        let (paths, replaced) = if plan.moves.is_empty() {
            (files, BTreeMap::new())
        } else {
            (BTreeMap::new(), files)
        };
        Ok(Change {
            live: plan.backend.map(|backend| Live {
                backend,
                paths,
                replaced,
                attempted: 0,
            }),
            before: self.files.scheduler.clone(),
            declarations: self.declarations_hash()?,
            migration,
            retired,
            after,
            prior_state,
            initial_state: serde_json::to_string_pretty(&states)?,
            carried: None,
            evidence,
            selected: plan.selected.clone(),
            applied: false,
            fingerprint: plan.fingerprint.clone(),
            agent,
        })
    }
}

// Every test here needs a workspace.
#[cfg(all(test, unix))]
mod tests;
