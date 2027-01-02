use crate::{Workspace, digest, runner::Ledger};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

pub(crate) const JOBS: &str = ".ajob/jobs.toml";
pub(crate) const MARU: &str = ".maru/jobs.json";
pub(crate) const SCHEDULER: &str = ".ajob/scheduler.json";
pub(crate) const LEDGER: &str = ".ajob/receipts.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    Launchd,
    Systemd,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Observation {
    // None means absent. A present file must match the expected bytes.
    pub files: BTreeMap<PathBuf, Option<bool>>,
    pub enabled: bool,
    pub active: bool,
}

impl Observation {
    pub fn loaded(&self) -> bool {
        self.enabled && self.active && self.files.values().all(|v| *v == Some(true))
    }

    pub fn absent(&self) -> bool {
        !self.enabled && !self.active && self.files.values().all(Option::is_none)
    }

    pub fn check_removal(&self, unit: &Unit, host: &dyn Host) -> Result<()> {
        ensure!(
            !self.files.values().any(|v| *v == Some(false)),
            "foreign file for {}",
            unit.label
        );
        ensure!(
            !(self.enabled || self.active) || self.files.values().all(Option::is_some),
            "Missing registration file for {}. Verify ownership before manual removal. Run: {}\nThen preview rollback again.",
            unit.label,
            host.removal_guidance(unit, self)
        );
        Ok(())
    }
}

pub trait Host {
    fn backend(&self) -> Backend;
    fn observe(&self, unit: &Unit) -> Result<Observation>;
    fn register(&self, unit: &Unit) -> Result<()>;
    fn remove(&self, unit: &Unit) -> Result<()>;
    /// When the active timer fires next by its calendar, in Unix seconds, or
    /// `None` if this scheduler cannot be asked. It is an error if it gives no
    /// time, which also happens while the run that it started is active.
    fn next_fire(&self, _unit: &Unit) -> Result<Option<u64>> {
        Ok(None)
    }
    fn removal_guidance(&self, _unit: &Unit, _observed: &Observation) -> String {
        "consult the scheduler administrator".into()
    }
    fn warning(&self) -> Option<String> {
        None
    }
}

pub trait Renderer {
    fn host(&self) -> Option<&dyn Host> {
        None
    }

    fn render(&self, root: &Path, job: Option<&Job>) -> Result<Unit>;

    /// Set when `unit` is exactly what this version renders, except that it
    /// names the executable of one Suite version instead of the launcher.
    fn pinned(&self, _root: &Path, _job: Option<&Job>, _unit: &Unit) -> Result<Option<Pinned>> {
        Ok(None)
    }
}

/// The Suite version whose executable a registration made by ajob 0.4.0 or
/// 0.5.0 names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pinned {
    pub version: String,
    /// The executable still exists.
    pub present: bool,
}

pub(crate) enum Registration {
    Current,
    Pinned(Pinned),
    Differs,
}

impl Registration {
    /// The registration runs this job as this version would.
    pub(crate) fn works(&self) -> bool {
        match self {
            Self::Current => true,
            Self::Pinned(pinned) => pinned.present,
            Self::Differs => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Owner {
    Maru,
    External,
    Ajob,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Unit {
    pub id: String,
    pub label: String,
    pub owner: Owner,
    #[serde(default)]
    pub guard: bool,
    pub active: bool,
    #[serde(default)]
    pub disabled: bool,
    pub contents: String,
    // The service and timer share one registration, fingerprint and rollback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timer: Option<String>,
    // Normalized job observed by the scheduler adapter for legacy units.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed: Option<Job>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declaration_hash: Option<String>,
}

impl Unit {
    pub fn replacement(
        id: &str,
        label: String,
        contents: String,
        job: Option<&Job>,
    ) -> Result<Self> {
        Ok(Self {
            id: id.into(),
            label,
            contents,
            timer: None,
            owner: Owner::Ajob,
            guard: job.is_none(),
            active: true,
            disabled: false,
            observed: None,
            declaration_hash: job.map(digest).transpose()?,
        })
    }
}

#[derive(Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Scheduler {
    pub backend: Option<Backend>,
    pub units: Vec<Unit>,
    #[serde(default)]
    pub health: BTreeMap<String, String>,
    #[serde(default)]
    pub fail_activation: Option<String>,
}

// Preserve the original simulation fields, including empty health and null
// failActivation. Neither field is allowed in a live inventory.
impl Serialize for Scheduler {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut out =
            serializer.serialize_struct("Scheduler", if self.backend.is_some() { 2 } else { 3 })?;
        out.serialize_field("units", &self.units)?;
        if let Some(backend) = self.backend {
            out.serialize_field("backend", &backend)?;
        } else {
            out.serialize_field("health", &self.health)?;
            out.serialize_field("failActivation", &self.fail_activation)?;
        }
        out.end()
    }
}

impl Scheduler {
    pub(crate) fn check_mode(&self, renderer: &impl Renderer) -> Result<()> {
        ensure!(
            self.backend == renderer.host().map(Host::backend),
            "inventory mode or scheduler mismatch, use --live and the matching scheduler only for live inventories"
        );
        Ok(())
    }

    pub(crate) fn for_id(&self, id: &str) -> Vec<&Unit> {
        self.units.iter().filter(|u| u.id == id).collect()
    }

    /// The registration that `unit` takes the place of, under the same label.
    pub(crate) fn replaced(&self, unit: &Unit) -> Option<&Unit> {
        self.units
            .iter()
            .find(|u| u.owner == Owner::Ajob && u.label == unit.label && *u != unit)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        let mut labels = BTreeSet::new();
        for unit in &self.units {
            if self.backend.is_some() {
                ensure!(
                    unit.owner == Owner::Ajob && unit.observed.is_none(),
                    "foreign unit in live inventory"
                );
            }
            ensure!(
                (unit.id == "guard" || valid_id(&unit.id))
                    && !unit.label.is_empty()
                    && labels.insert(&unit.label),
                "invalid ID, duplicate or empty unit label"
            );
            ensure!(
                unit.id != "guard" || (unit.guard && unit.owner == Owner::Ajob),
                "reserved guard ID"
            );
        }
        Ok(())
    }
}

#[derive(Serialize)]
pub(crate) struct Files {
    pub maru: Option<String>,
    pub jobs: Option<String>,
    pub scheduler: String,
}

pub(crate) struct Snapshot {
    pub files: Files,
    pub legacy: Jobs,
    pub invalid_legacy: bool,
    pub imported: BTreeSet<String>,
    pub jobs: Jobs,
    pub scheduler: Scheduler,
    pub ledger: Ledger,
    pub evidence: BTreeMap<String, crate::legacy::Evidence>,
}

impl Workspace {
    pub fn check_mode(&self, renderer: &impl Renderer) -> Result<()> {
        self.snapshot()?.scheduler.check_mode(renderer)
    }

    /// The scheduler of the inventory and whether it is live. A simulated one
    /// does not name it, so its units do. `None` before ajob registers any.
    pub fn backend(&self) -> Result<(Option<Backend>, bool)> {
        let scheduler = self.snapshot()?.scheduler;
        if scheduler.backend.is_some() {
            return Ok((scheduler.backend, true));
        }
        let unit = scheduler.units.iter().find(|u| u.owner == Owner::Ajob);
        let backend = unit.map(|unit| match unit.timer {
            Some(_) => Backend::Systemd,
            None => Backend::Launchd,
        });
        Ok((backend, false))
    }

    pub(crate) fn snapshot(&self) -> Result<Snapshot> {
        self.snapshot_for(None)
    }

    pub(crate) fn snapshot_for(&self, first: Option<Scheduler>) -> Result<Snapshot> {
        let inventory = self.read(SCHEDULER)?;
        let scheduler = if let Some(text) = &inventory {
            let parsed: Scheduler = serde_json::from_str(text)
                .map_err(|_| anyhow::anyhow!("invalid scheduler inventory"))?;
            if parsed.backend.is_some() {
                let raw: serde_json::Value = serde_json::from_str(text)
                    .map_err(|_| anyhow::anyhow!("invalid scheduler inventory"))?;
                ensure!(
                    raw.get("health").is_none() && raw.get("failActivation").is_none(),
                    "live inventory cannot contain simulation fields"
                );
            }
            parsed
        } else {
            first.context("missing scheduler inventory")?
        };
        scheduler.validate()?;
        let manifest = self.read(MARU);
        let mut invalid_legacy = manifest.is_err();
        let files = Files {
            scheduler: inventory.unwrap_or_default(),
            jobs: self.read(JOBS)?,
            maru: manifest.ok().flatten(),
        };
        // A broken legacy manifest must not stop independent explicit jobs.
        // Imports require a valid manifest, and cutovers retain their dependency
        // in the journal even when the source disappears.
        let mut legacy = Jobs::default();
        if let Some(text) = &files.maru {
            match Jobs::legacy(text) {
                Ok(parsed) if parsed.validate().is_ok() => legacy = parsed,
                _ => invalid_legacy = true,
            }
        }
        let jobs = match &files.jobs {
            Some(text) => {
                toml::from_str(text).map_err(|_| anyhow::anyhow!("invalid .ajob/jobs.toml"))?
            }
            None => Jobs::default(),
        };
        jobs.validate()?;
        if scheduler.backend.is_some() {
            ensure!(
                jobs.jobs
                    .iter()
                    .all(|j| j.external_label.is_none() && j.external_guard.is_none()),
                "external ownership is unsupported in live mode"
            );
        }
        let evidence = self.evidence(&legacy);
        let ledger = self.ledger()?;
        Ok(Snapshot {
            files,
            legacy,
            imported: self.imported_ids()?,
            invalid_legacy,
            jobs,
            scheduler,
            ledger,
            evidence,
        })
    }
}

impl Snapshot {
    pub fn ids(&self) -> BTreeSet<String> {
        self.legacy
            .jobs
            .iter()
            .chain(&self.jobs.jobs)
            .map(|j| &j.id)
            .chain(self.scheduler.units.iter().map(|u| &u.id))
            .chain(self.scheduler.health.keys())
            .chain(self.ledger.keys())
            .filter(|id| *id != "guard")
            .cloned()
            .collect()
    }

    pub fn check_legacy(&self, root: &Path, job: &Job, owner: Owner) -> Option<&'static str> {
        let units = self.scheduler.for_id(&job.id);
        let mains: Vec<_> = units.iter().filter(|u| !u.guard).collect();
        if !self.check_labels(root, job, owner)
            || mains.len() != 1
            || units.len() > 2
            || units.iter().any(|u| {
                u.owner != owner || !u.active || u.disabled || u.contents.trim().is_empty()
            })
        {
            return Some("missing, duplicate or conflicting registration");
        }
        // Enabled is an installation preference, not part of the registered
        // launch command. Loaded/disabled registration is checked above.
        if units.iter().any(|u| {
            !u.observed.as_ref().is_some_and(|observed| {
                let mut expected = job.clone();
                if owner == Owner::Maru {
                    expected.enabled = observed.enabled;
                }
                observed == &expected
            })
        }) {
            return Some("registered command, schedule or guard differs");
        }
        None
    }

    /// The declaration of a unit. None for the guard and for an undeclared job.
    pub(crate) fn job_of(&self, unit: &Unit) -> Option<&Job> {
        self.jobs.get(&unit.id).filter(|_| !unit.guard)
    }

    /// How the registration of one job, or of the guard, compares with the one
    /// this version renders.
    pub(crate) fn registration(
        &self,
        renderer: &impl Renderer,
        root: &Path,
        job: Option<&Job>,
    ) -> Result<Registration> {
        let units = self
            .scheduler
            .for_id(job.map_or("guard", |job| job.id.as_str()));
        if units == [&renderer.render(root, job)?] {
            return Ok(Registration::Current);
        }
        let [unit] = units[..] else {
            return Ok(Registration::Differs);
        };
        Ok(renderer
            .pinned(root, job, unit)?
            .map_or(Registration::Differs, Registration::Pinned))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Jobs {
    pub schema: u32,
    pub jobs: Vec<Job>,
}

impl Default for Jobs {
    fn default() -> Self {
        Self {
            schema: 2,
            jobs: vec![],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Job {
    pub id: String,
    pub agent_id: Option<String>,
    pub legacy_schedule_id: Option<String>,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub retired: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub program: Option<Program>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps: Option<Vec<Step>>,
    pub schedule: Schedule,
    pub logs: Logs,
    // Explicit ownership needed to take over a separately registered schedule.
    pub external_label: Option<String>,
    pub external_guard: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heavy: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Step {
    pub id: String,
    pub program: Program,
    #[serde(default)]
    pub on_failure: OnFailure,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip_unchanged: Option<SkipUnchanged>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cooldown: Option<Cooldown>,
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OnFailure {
    #[default]
    Stop,
    Continue,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SkipUnchanged {
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Cooldown {
    pub exit_codes: Vec<u8>,
    pub seconds: u64,
}

impl Job {
    pub(crate) fn programs(&self) -> impl Iterator<Item = &Program> {
        self.program
            .iter()
            .chain(self.steps.iter().flatten().map(|s| &s.program))
    }

    pub(crate) fn needs_supervision(&self) -> bool {
        self.timeout_seconds.is_some() || self.steps.is_some()
    }

    fn validate_payload(&self) -> Result<()> {
        ensure!(
            self.program.is_some() != self.steps.is_some(),
            "declare exactly one of program or steps"
        );
        for program in self.programs() {
            ensure!(!program.command.trim().is_empty(), "missing program");
            crate::child::validate_secrets(program)?;
        }
        let Some(steps) = &self.steps else {
            return Ok(());
        };
        ensure!(!steps.is_empty(), "steps must not be empty");
        let mut seen = BTreeSet::new();
        for step in steps {
            ensure!(
                valid_id(&step.id) && seen.insert(&step.id),
                "invalid, duplicate or reserved step ID"
            );
            if let Some(limit) = step.timeout_seconds {
                ensure!(
                    limit > 0 && self.timeout_seconds.is_none_or(|job| limit <= job),
                    "step {}: timeoutSeconds must be positive and within the job timeout",
                    step.id
                );
            }
            if let Some(cooldown) = &step.cooldown {
                ensure!(
                    cooldown.seconds > 0
                        && !cooldown.exit_codes.is_empty()
                        && !cooldown
                            .exit_codes
                            .iter()
                            .any(|code| matches!(code, 0 | 75)),
                    "step {}: use positive cooldown seconds and failure exit codes other than 75",
                    step.id
                );
            }
            if let Some(skip) = &step.skip_unchanged {
                crate::runner::inputs::validate(&skip.paths)
                    .with_context(|| format!("step {}", step.id))?;
            }
        }
        Ok(())
    }
}

fn enabled() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Program {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(
        default,
        rename = "secretEnv",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub secret_env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Logs {
    pub dir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Schedule {
    pub hour: Option<u8>,
    pub minute: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cron: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_zone: Option<String>,
    #[serde(default)]
    pub days_of_week: Vec<u8>,
    #[serde(default)]
    pub recovery_interval_seconds: u64,
    #[serde(default)]
    pub recovery_mode: Mode,
    #[serde(default)]
    pub run_at_load: bool,
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Mode {
    #[default]
    Repeat,
    MissedFire,
}

pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id != "guard"
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

impl Jobs {
    // Preserve the legacy deny_unknown_fields boundary, even for nulls and
    // empty tables. Parse the original text to retain duplicate-key checks.
    fn legacy(text: &str) -> Result<Self> {
        let raw: serde_json::Value = serde_json::from_str(text)?;
        for job in raw["jobs"].as_array().into_iter().flatten() {
            for field in [
                "/steps",
                "/heavy",
                "/timeoutSeconds",
                "/program/secretEnv",
                "/schedule/cron",
                "/schedule/timeZone",
            ] {
                ensure!(
                    job.pointer(field).is_none(),
                    "unsupported legacy declaration"
                );
            }
        }
        Ok(serde_json::from_str(text)?)
    }

    pub(crate) fn get(&self, id: &str) -> Option<&Job> {
        self.jobs.iter().find(|j| j.id == id)
    }

    fn validate(&self) -> Result<()> {
        ensure!(self.schema == 2, "only schema 2 declarations are supported");
        let mut seen = BTreeSet::new();
        for j in &self.jobs {
            ensure!(
                valid_id(&j.id) && seen.insert(&j.id),
                "job {}: invalid, duplicate or reserved job ID",
                j.id
            );
            j.validate_payload()
                .with_context(|| format!("job {}", j.id))?;
            ensure!(
                j.external_label.is_some() || j.external_guard.is_none(),
                "job {}: external guard requires an explicit owner",
                j.id
            );
            let s = &j.schedule;
            s.calendar()
                .map_err(|_| anyhow::anyhow!("invalid schedule for {}", j.id))?;
            ensure!(
                j.timeout_seconds != Some(0),
                "job {}: timeoutSeconds must be positive",
                j.id
            );
            ensure!(
                s.recovery_mode != Mode::MissedFire || s.recovery_interval_seconds > 0,
                "job {}: missedFire requires a positive interval",
                j.id
            );
        }
        Ok(())
    }
}
