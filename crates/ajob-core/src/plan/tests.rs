use super::*;
use crate::legacy::legacy_path;
use sha2::{Digest, Sha256};
use std::{fs, path::Path};

struct Simulated;
impl Renderer for Simulated {
    fn render(&self, _: &Path, job: Option<&Job>) -> Result<Unit> {
        let id = job.map_or("guard", |j| &j.id);
        Unit::replacement(id, format!("replacement-{id}"), "synthetic".into(), job)
    }
}

fn assert_journaled_carry(workspace: &Workspace, success: Option<(&str, u64)>) {
    let history = workspace.history().unwrap();
    let change = history.last().unwrap();
    assert!(!change.applied);
    let carried = change.carried.as_ref().unwrap();
    let evidence = change.evidence.as_ref().unwrap();
    assert_eq!(carried.len(), usize::from(success.is_some()));
    for (id, record) in evidence {
        assert_eq!(carried.get(id).copied(), record.best);
    }
    if let Some((id, fire)) = success {
        assert_eq!(carried[id].fire, fire);
    }
}

#[test]
fn interrupted_import_recovers_after_every_durable_publication() {
    // Interrupt the actual writer, including between per-job flag writes.
    // Dropping the lock and reopening also exercises recovery from disk.
    let boundaries = [
        RECOVERY,
        SCHEDULER,
        MARU,
        &legacy_path("alpha"),
        &legacy_path("sample"),
        JOBS,
        STATE,
        SCHEDULER,
        RECOVERY,
    ];
    for (index, expected) in boundaries.into_iter().enumerate() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::create_dir_all(root.join(".maru/jobs-state")).unwrap();
        fs::create_dir(root.join(".ajob")).unwrap();
        let mut legacy: Jobs =
            serde_json::from_str(include_str!("../../../../tests/fixtures/jobs.json")).unwrap();
        let mut alpha = legacy.jobs[0].clone();
        alpha.id = "alpha".into();
        legacy.jobs.push(alpha);
        let hash = format!("{:x}", Sha256::digest(root.as_os_str().as_encoded_bytes()));
        let mut scheduler = Scheduler::default();
        for job in legacy
            .jobs
            .iter()
            .filter(|j| matches!(j.id.as_str(), "alpha" | "sample"))
        {
            for prefix in ["", "guard."] {
                scheduler.units.push(Unit {
                    id: job.id.clone(),
                    owner: Owner::Maru,
                    active: true,
                    disabled: false,
                    label: format!("com.maru.job.{prefix}{}.{}", job.id, &hash[..8]),
                    guard: !prefix.is_empty(),
                    contents: "legacy".into(),
                    timer: None,
                    observed: Some(job.clone()),
                    declaration_hash: None,
                });
            }
        }
        let manifest = serde_json::to_vec(&legacy).unwrap();
        let initial = r#"{"agentEnabled":true,"lastSuccessAt":12}"#;
        fs::write(root.join(MARU), &manifest).unwrap();
        fs::write(root.join(legacy_path("sample")), initial).unwrap();
        fs::write(
            root.join(SCHEDULER),
            serde_json::to_vec(&scheduler).unwrap(),
        )
        .unwrap();
        let crash = std::panic::catch_unwind(|| {
            let workspace = Workspace::lock(&root).unwrap();
            let preview = workspace
                .change(&Simulated, Action::Import, &[], None, false)
                .unwrap();
            assert_eq!(preview.selected, ["alpha", "sample"]);
            workspace.interrupt_after.set(index + 1);
            workspace
                .change(
                    &Simulated,
                    Action::Import,
                    &[],
                    Some(&preview.fingerprint),
                    false,
                )
                .unwrap();
        })
        .unwrap_err();
        assert_eq!(*crash.downcast::<String>().unwrap(), expected);
        let workspace = Workspace::lock(&root).unwrap();
        let interrupted = workspace.snapshot().unwrap();
        for id in ["alpha", "sample"] {
            let units = interrupted.scheduler.for_id(id);
            assert!(units.iter().filter(|u| !u.guard && u.active).count() <= 1);
            if units.iter().any(|u| u.owner == Owner::Ajob) {
                assert!(!interrupted.legacy.get(id).unwrap().enabled);
                assert_eq!(
                    interrupted.evidence[id]
                        .checked_state()
                        .unwrap()
                        .agent_enabled,
                    Some(false)
                );
            }
        }
        let preview = workspace
            .change(&Simulated, Action::Rollback, &[], None, false)
            .unwrap();
        // Interrupt the actual rollback before it restores anything. Even
        // the incomplete activations must save an explicit empty decision.
        assert!(preview.carried_success.is_empty());
        workspace.interrupt_after.set(1);
        let crash = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            workspace
                .change(
                    &Simulated,
                    Action::Rollback,
                    &[],
                    Some(&preview.fingerprint),
                    false,
                )
                .unwrap();
        }))
        .unwrap_err();
        assert_eq!(*crash.downcast::<String>().unwrap(), RECOVERY);
        drop(workspace);
        let workspace = Workspace::lock(&root).unwrap();
        assert_journaled_carry(&workspace, None);
        let preview = workspace
            .change(&Simulated, Action::Rollback, &[], None, false)
            .unwrap();
        workspace
            .change(
                &Simulated,
                Action::Rollback,
                &[],
                Some(&preview.fingerprint),
                false,
            )
            .unwrap();
        assert_eq!(
            workspace.snapshot().unwrap().scheduler.units,
            scheduler.units
        );
        assert_eq!(fs::read(root.join(MARU)).unwrap(), manifest);
        assert_eq!(
            fs::read_to_string(root.join(legacy_path("sample"))).unwrap(),
            initial
        );
        assert!(!root.join(legacy_path("alpha")).exists());
        assert!(!root.join(JOBS).exists() && !root.join(STATE).exists());
        assert!(workspace.history().unwrap().is_empty());
    }
}

/// Independent copy of the legacy runner's `last_success_covers_fire` rule.
fn legacy_covers(state: &serde_json::Value, fire: u64) -> bool {
    let baseline = state["installBaselineAt"]
        .as_u64()
        .is_some_and(|at| at >= fire);
    let success = match (
        state["lastSuccessAt"].as_u64(),
        state["lastSuccessFireAt"].as_u64(),
    ) {
        (Some(at), Some(success_fire)) => at >= success_fire && success_fire >= fire,
        _ => false,
    };
    baseline || success
}

#[test]
fn interrupted_rollback_still_carries_a_completed_fire() {
    let mut index = 1;
    loop {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::create_dir_all(root.join(".maru/jobs-state")).unwrap();
        fs::create_dir(root.join(".ajob")).unwrap();
        let mut legacy: Jobs =
            serde_json::from_str(include_str!("../../../../tests/fixtures/jobs.json")).unwrap();
        legacy.jobs[0].program.as_mut().unwrap().args = vec!["-c".into(), "true".into()];
        legacy.jobs[0].program.as_mut().unwrap().env.clear();
        let hash = format!("{:x}", Sha256::digest(root.as_os_str().as_encoded_bytes()));
        let mut scheduler = Scheduler::default();
        for prefix in ["", "guard."] {
            scheduler.units.push(Unit {
                id: "sample".into(),
                owner: Owner::Maru,
                active: true,
                disabled: false,
                label: format!("com.maru.job.{prefix}sample.{}", &hash[..8]),
                guard: !prefix.is_empty(),
                contents: "legacy".into(),
                observed: Some(legacy.jobs[0].clone()),
                declaration_hash: None,
                timer: None,
            });
        }
        let manifest = serde_json::to_vec(&legacy).unwrap();
        let initial =
            r#"{"agentEnabled":true,"lastSuccessAt":12,"lastSuccessFireAt":10,"unknownField":[1]}"#;
        fs::write(root.join(MARU), &manifest).unwrap();
        fs::write(root.join(legacy_path("sample")), initial).unwrap();
        fs::write(
            root.join(SCHEDULER),
            serde_json::to_vec(&scheduler).unwrap(),
        )
        .unwrap();
        {
            let workspace = Workspace::lock(&root).unwrap();
            let preview = workspace
                .change(&Simulated, Action::Import, &[], None, false)
                .unwrap();
            workspace
                .change(
                    &Simulated,
                    Action::Import,
                    &[],
                    Some(&preview.fingerprint),
                    false,
                )
                .unwrap();
        }
        let mut ran = 0;
        crate::tick(&root, &Simulated, |_, result| {
            result.unwrap();
            ran += 1;
        })
        .unwrap();
        assert_eq!(ran, 1);
        let workspace = Workspace::lock(&root).unwrap();
        let fire = workspace.states().unwrap()["sample"]
            .last_success_fire_at
            .unwrap();
        assert!(!legacy_covers(
            &serde_json::from_str(initial).unwrap(),
            fire
        ));
        let preview = workspace
            .change(&Simulated, Action::Rollback, &[], None, false)
            .unwrap();
        assert_eq!(preview.carried_success["sample"], fire);
        workspace.interrupt_after.set(index);
        let crash = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            workspace
                .change(
                    &Simulated,
                    Action::Rollback,
                    &[],
                    Some(&preview.fingerprint),
                    false,
                )
                .unwrap();
        }));
        drop(workspace);
        let workspace = Workspace::lock(&root).unwrap();
        if crash.is_err() {
            // The final write removes the entry. Every earlier boundary
            // must have saved the exact best pair for the next rollback.
            if index == 1 || !workspace.history().unwrap().is_empty() {
                assert_journaled_carry(&workspace, Some(("sample", fire)));
            }
            let interrupted = workspace.snapshot().unwrap();
            let units = interrupted.scheduler.for_id("sample");
            assert!(units.iter().filter(|u| !u.guard && u.active).count() <= 1);
            let preview = workspace
                .change(&Simulated, Action::Rollback, &[], None, false)
                .unwrap();
            workspace
                .change(
                    &Simulated,
                    Action::Rollback,
                    &[],
                    Some(&preview.fingerprint),
                    false,
                )
                .unwrap();
        }
        assert_eq!(
            workspace.snapshot().unwrap().scheduler.units,
            scheduler.units
        );
        assert_eq!(fs::read(root.join(MARU)).unwrap(), manifest);
        let restored: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(root.join(legacy_path("sample"))).unwrap())
                .unwrap();
        assert_eq!(restored["agentEnabled"], true);
        assert_eq!(restored["unknownField"], serde_json::json!([1]));
        assert!(legacy_covers(&restored, fire), "boundary {index}");
        assert!(!legacy_covers(&restored, fire + 7 * 86400));
        assert!(!root.join(JOBS).exists());
        assert!(workspace.history().unwrap().is_empty());
        if crash.is_ok() {
            break;
        }
        index += 1;
    }
    assert!(index > 3, "every rollback write was interrupted once");
}

#[test]
fn only_successes_of_the_installed_revision_advance_the_owning_import() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    fs::create_dir_all(root.join(".maru/jobs-state")).unwrap();
    fs::create_dir(root.join(".ajob")).unwrap();
    let legacy: Jobs =
        serde_json::from_str(include_str!("../../../../tests/fixtures/jobs.json")).unwrap();
    let hash = format!("{:x}", Sha256::digest(root.as_os_str().as_encoded_bytes()));
    let mut scheduler = Scheduler::default();
    for prefix in ["", "guard."] {
        scheduler.units.push(Unit {
            id: "sample".into(),
            owner: Owner::Maru,
            active: true,
            disabled: false,
            label: format!("com.maru.job.{prefix}sample.{}", &hash[..8]),
            guard: !prefix.is_empty(),
            contents: "legacy".into(),
            observed: Some(legacy.jobs[0].clone()),
            declaration_hash: None,
            timer: None,
        });
    }
    fs::write(root.join(MARU), serde_json::to_vec(&legacy).unwrap()).unwrap();
    fs::write(
        root.join(SCHEDULER),
        serde_json::to_vec(&scheduler).unwrap(),
    )
    .unwrap();
    let workspace = Workspace::lock(&root).unwrap();
    let preview = workspace
        .change(&Simulated, Action::Import, &[], None, false)
        .unwrap();
    workspace
        .change(
            &Simulated,
            Action::Import,
            &[],
            Some(&preview.fingerprint),
            false,
        )
        .unwrap();
    // Stack a later change without a migration above the import.
    let mut history = workspace.history().unwrap();
    let top = serde_json::to_value(&history[0]).unwrap();
    let mut top: Change = serde_json::from_value(top).unwrap();
    top.migration = None;
    top.evidence = None;
    history.push(top);
    workspace.save(RECOVERY, &history).unwrap();
    let revision = history[0].evidence.as_ref().unwrap()["sample"]
        .revision
        .clone();
    let receipt = |code: i32, fire: u64, at: u64, revision: &str| -> crate::Receipt {
        serde_json::from_value(serde_json::json!({
            "requestId":"r","runId":format!("{fire}-{at}"),"source":"manual","jobRevision":revision,
            "scheduledFireAt":fire,"admittedAt":fire,"startedAt":fire,"finishedAt":at,
            "processOutcome":"exited","exitCode":code,"verificationOutcome":"notRequested",
            "ledgerRecorded":false,"coalescedInto":null,"owner":null,"child":null
        }))
        .unwrap()
    };
    let evidence = || workspace.history().unwrap()[0].evidence.clone().unwrap()["sample"].clone();
    // A failure never touches the record.
    workspace
        .record_evidence("sample", &receipt(1, 100, 110, &revision))
        .unwrap();
    assert!(evidence().last.is_none() && evidence().best.is_none());
    // Another revision mirrors the state pair but proves nothing.
    workspace
        .record_evidence("sample", &receipt(0, 100, 110, "other"))
        .unwrap();
    assert_eq!(
        evidence().last,
        Some(Pair {
            fire: Some(100),
            at: Some(110)
        })
    );
    assert!(evidence().best.is_none());
    // The installed revision advances the owning import below the stack.
    workspace
        .record_evidence("sample", &receipt(0, 200, 210, &revision))
        .unwrap();
    assert_eq!(evidence().best, Some(Carried { fire: 200, at: 210 }));
    assert!(workspace.history().unwrap()[1].evidence.is_none());
    // A weaker later success cannot lower the strongest pair.
    workspace
        .record_evidence("sample", &receipt(0, 150, 160, &revision))
        .unwrap();
    assert_eq!(evidence().best, Some(Carried { fire: 200, at: 210 }));
    assert_eq!(
        evidence().last,
        Some(Pair {
            fire: Some(150),
            at: Some(160)
        })
    );
}

#[test]
fn simulated_inventory_and_plan_keep_their_wire_format() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = Workspace::lock(tmp.path()).unwrap();
    let inventory = serde_json::to_string(&Scheduler::default()).unwrap();
    assert_eq!(
        inventory,
        r#"{"units":[],"health":{},"failActivation":null}"#
    );
    workspace.write(SCHEDULER, inventory.as_bytes()).unwrap();
    workspace
        .write(
            JOBS,
            br#"schema = 2
[[jobs]]
id = "demo"
title = "Fixture"
program = {command = "fixture"}
schedule = {hour = 2, minute = 3}
logs = {dir = "logs"}
"#,
        )
        .unwrap();
    let (state, mut plan) = workspace
        .assess(&Simulated, Action::Install, &[], false, &[], now())
        .unwrap();
    // Normalize the random workspace root in the base commit's fingerprint input.
    plan.fingerprint.clear();
    let fixed = digest(&(
        Path::new("/fixture"),
        &plan,
        Vec::<String>::new(),
        &state.files,
        &state.evidence,
        workspace.read(STATE).unwrap(),
        workspace.read(LEDGER).unwrap(),
        workspace.read(RECOVERY).unwrap(),
        false,
    ))
    .unwrap();
    assert_eq!(
        fixed,
        "c8863c49af78f51655505ab39f533f9b81e2b1a5dc64831d0fb0f1c5cd337b8b"
    );
}

use std::cell::{Cell, RefCell};

#[derive(Default)]
struct MemoryHost {
    units: RefCell<BTreeMap<String, (bool, bool)>>,
    step: Cell<usize>,
    fault: Cell<usize>,
    crash: Cell<bool>,
    // Renders as a version that names its own executable.
    old: Cell<bool>,
    // That executable is gone.
    gone: Cell<bool>,
    contents: RefCell<BTreeMap<String, String>>,
    registered: RefCell<Vec<String>>,
    // Cannot recognize what another version registered.
    standalone: Cell<bool>,
    // Removing this registration takes a minute.
    slow: Cell<&'static str>,
    // What the scheduler says about the next fire of every timer.
    next: Cell<Option<u64>>,
}

impl Renderer for MemoryHost {
    fn host(&self) -> Option<&dyn Host> {
        Some(self)
    }
    fn render(&self, root: &Path, job: Option<&Job>) -> Result<Unit> {
        let mut unit = Simulated.render(root, job)?;
        if self.old.get() {
            unit.contents = "pinned".into();
        }
        Ok(unit)
    }
    fn pinned(&self, root: &Path, job: Option<&Job>, unit: &Unit) -> Result<Option<Pinned>> {
        if self.standalone.get() {
            return Ok(None);
        }
        let mut pinned = Simulated.render(root, job)?;
        pinned.contents = "pinned".into();
        Ok((pinned == *unit).then(|| Pinned {
            version: "0.5.0".into(),
            present: !self.gone.get(),
        }))
    }
}

impl MemoryHost {
    fn step(&self) -> Result<()> {
        let step = self.step.get() + 1;
        self.step.set(step);
        if step == self.fault.get() {
            if self.crash.get() {
                panic!("simulated stop")
            }
            bail!("injected host error")
        }
        Ok(())
    }
}

impl Host for MemoryHost {
    fn backend(&self) -> Backend {
        Backend::Launchd
    }
    fn observe(&self, u: &Unit) -> Result<Observation> {
        self.step()?;
        let (file, loaded) = self.units.borrow().get(&u.id).copied().unwrap_or_default();
        Ok(Observation {
            files: BTreeMap::from([(
                u.label.clone().into(),
                file.then(|| self.contents.borrow()[&u.id] == u.contents),
            )]),
            active: loaded,
            enabled: loaded,
        })
    }
    fn next_fire(&self, u: &Unit) -> Result<Option<u64>> {
        let loaded = self.units.borrow().get(&u.id).is_some_and(|u| u.1);
        ensure!(loaded, "{} is not loaded", u.id);
        match self.next.get() {
            Some(0) => bail!("no next fire"),
            next => Ok(next),
        }
    }
    fn register(&self, u: &Unit) -> Result<()> {
        assert!(!self.units.borrow().contains_key(&u.id));
        assert!(!u.guard || self.units.borrow().contains_key("demo"));
        self.registered.borrow_mut().push(u.id.clone());
        self.contents
            .borrow_mut()
            .insert(u.id.clone(), u.contents.clone());
        self.units.borrow_mut().insert(u.id.clone(), (true, false));
        self.step()?;
        self.units.borrow_mut().insert(u.id.clone(), (true, true));
        self.step()
    }
    fn remove(&self, u: &Unit) -> Result<()> {
        self.units.borrow_mut().entry(u.id.clone()).or_default().1 = false;
        self.step()?;
        self.units.borrow_mut().remove(&u.id);
        if u.id == self.slow.get() {
            self.slow.take();
            crate::runner::AHEAD.set(crate::runner::AHEAD.get() + 60);
        }
        self.step()
    }
}

fn live_fixture() -> (tempfile::TempDir, Workspace) {
    let tmp = tempfile::tempdir().unwrap();
    let ws = Workspace::lock(tmp.path()).unwrap();
    ws.write(
        JOBS,
        br#"schema = 2
[[jobs]]
id = "demo"
title = "Fixture"
program = {command = "fixture"}
schedule = {hour = 2, minute = 3}
logs = {dir = "logs"}
"#,
    )
    .unwrap();
    (tmp, ws)
}

fn confirmed(ws: &Workspace, host: &MemoryHost, action: Action) -> Result<()> {
    let preview = ws.change(host, action, &[], None, false)?;
    ws.change(host, action, &[], Some(&preview.fingerprint), false)?;
    Ok(())
}

fn finish_live_recovery(tmp: &tempfile::TempDir, host: &MemoryHost) {
    let ws = Workspace::lock(tmp.path()).unwrap();
    host.fault.set(0);
    if !host.units.borrow().is_empty() {
        assert!(!ws.history().unwrap().is_empty(), "untracked registration");
    }
    if !ws.history().unwrap().is_empty() {
        confirmed(&ws, host, Action::Rollback).unwrap();
    }
    assert!(host.units.borrow().is_empty());
    assert!(ws.read(SCHEDULER).unwrap().is_none());
    assert!(ws.history().unwrap().is_empty());
}

#[test]
fn live_host_failures_and_stops_at_every_step_are_recoverable() {
    for action in [Action::Install, Action::Rollback] {
        for crash in [false, true] {
            for index in 1..40 {
                let (tmp, ws) = live_fixture();
                let host = MemoryHost::default();
                if action == Action::Rollback {
                    confirmed(&ws, &host, Action::Install).unwrap();
                }
                host.step.set(0);
                host.crash.set(crash);
                host.fault.set(index);
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    confirmed(&ws, &host, action)
                }));
                let finished = matches!(result, Ok(Ok(())));
                if finished {
                    assert_eq!(host.step.get() + 1, index);
                } else if crash {
                    assert_eq!(
                        *result.unwrap_err().downcast::<&str>().unwrap(),
                        "simulated stop"
                    );
                } else {
                    assert!(
                        format!("{:#}", result.unwrap().unwrap_err())
                            .contains("injected host error")
                    );
                    if action == Action::Install {
                        assert!(host.units.borrow().is_empty());
                    }
                }
                drop(ws);
                finish_live_recovery(&tmp, &host);
                if finished {
                    break;
                }
                assert!(index < 39);
            }
        }
    }
}

/// A live workspace that ajob 0.5.0 registered, with a job that is not due soon.
fn pinned_fixture() -> (tempfile::TempDir, Workspace, MemoryHost) {
    pinned_with(|jobs| jobs)
}

fn pinned_with(edit: impl FnOnce(String) -> String) -> (tempfile::TempDir, Workspace, MemoryHost) {
    let (tmp, ws) = live_fixture();
    let jobs = ws.read(JOBS).unwrap().unwrap();
    let hour = (0..24)
        .find(|hour| {
            let schedule: crate::Schedule = serde_json::from_value(
                serde_json::json!({"hour": hour, "minute": 3, "timeZone": "UTC"}),
            )
            .unwrap();
            schedule.fire(now() + 7200).unwrap() + 7200 < now()
        })
        .unwrap();
    // Without a zone, a move depends on `TZ`.
    let jobs = edit(jobs.replace("hour = 2", &format!("timeZone = \"UTC\", hour = {hour}")));
    ws.write(JOBS, jobs.as_bytes()).unwrap();
    let host = MemoryHost::default();
    host.old.set(true);
    confirmed(&ws, &host, Action::Install).unwrap();
    host.old.set(false);
    host.registered.take();
    (tmp, ws, host)
}

fn registrations(ws: &Workspace, host: &MemoryHost) -> Vec<String> {
    let scheduler = ws.snapshot().unwrap().scheduler;
    let units = host.units.borrow();
    assert_eq!(units.len(), scheduler.units.len());
    for unit in &scheduler.units {
        assert_eq!(units[&unit.id], (true, true));
        assert_eq!(host.contents.borrow()[&unit.id], unit.contents);
    }
    scheduler.units.into_iter().map(|u| u.contents).collect()
}

#[test]
fn a_move_replaces_every_registration_and_keeps_the_run_state() {
    let (_tmp, ws, host) = pinned_fixture();
    let mut states = ws.states().unwrap();
    states.get_mut("demo").unwrap().last_success_at = Some(7);
    ws.save(STATE, &states).unwrap();
    let before = ws.read(STATE).unwrap();

    let ids = ["demo".to_owned()];
    let named = ws
        .change(&host, Action::Install, &ids, None, false)
        .unwrap();
    assert!(named.selected.is_empty() && named.moves.is_empty());
    assert_eq!(named.excluded["demo"], MOVE_FIRST);

    let plan = ws.change(&host, Action::Install, &[], None, false).unwrap();
    assert_eq!(plan.selected, ["demo"]);
    assert_eq!(plan.moves.keys().collect::<Vec<_>>(), ["demo", "guard"]);
    confirmed(&ws, &host, Action::Install).unwrap();
    assert_eq!(*host.registered.borrow(), ["demo", "guard"]);
    assert_eq!(registrations(&ws, &host), ["synthetic", "synthetic"]);
    assert_eq!(ws.read(STATE).unwrap(), before);
    let again = ws.change(&host, Action::Install, &[], None, false).unwrap();
    assert!(again.selected.is_empty() && again.moves.is_empty());

    host.gone.set(true);
    let error = confirmed(&ws, &host, Action::Rollback).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("asuite install ajob --version 0.5.0")
    );
    host.gone.set(false);
    confirmed(&ws, &host, Action::Rollback).unwrap();
    assert_eq!(registrations(&ws, &host), ["pinned", "pinned"]);
    assert_eq!(ws.read(STATE).unwrap(), before);
    // The installation before the move can still be rolled back.
    confirmed(&ws, &host, Action::Rollback).unwrap();
    assert!(host.units.borrow().is_empty());
}

#[test]
fn a_move_waits_for_runs_and_fires() {
    let (_tmp, ws, host) = pinned_fixture();
    let job = |fire: u64| -> Job {
        use chrono::{TimeZone, Timelike, Utc};
        let at = Utc.timestamp_opt(fire as i64, 0).unwrap();
        serde_json::from_value(serde_json::json!({
            "id": "due", "title": "Due", "program": {"command": "x"}, "logs": {"dir": "logs"},
            "schedule": {"cron": format!("{} {} * * *", at.minute(), at.hour()), "timeZone": "UTC"}
        }))
        .unwrap()
    };
    let minute = now() / 60 * 60;
    let unit = &ws.snapshot().unwrap().scheduler.units[0];
    let check = |fire, since| check_window(&host, unit, &job(fire), since);
    assert!(check(minute + 60, now()).is_err());
    assert!(check(minute, minute + 29).is_err());
    assert!(check(minute, minute + 31).is_ok());
    assert!(check(minute + 600, now()).is_ok());

    let state = ws.snapshot().unwrap();
    let job = state.jobs.get("demo").unwrap();
    let row = crate::Receipt::new(job, crate::runner::Source::Manual).unwrap();
    ws.save(LEDGER, &BTreeMap::from([("demo", [row])])).unwrap();
    let blocked = || {
        let error = confirmed(&ws, &host, Action::Install).unwrap_err();
        assert!(
            error.to_string().starts_with("Change blocked for demo."),
            "{error}"
        );
        assert_eq!(registrations(&ws, &host), ["pinned", "pinned"]);
        error.to_string()
    };
    blocked();

    // Both processes are gone, but the interruption still holds its fire.
    let gone = crate::identity::Identity {
        pid: std::process::id(),
        start: "another process".into(),
    };
    let mut row = crate::Receipt::new(job, crate::runner::Source::Calendar).unwrap();
    row.process_outcome = crate::runner::Outcome::Interrupted;
    row.started_at = Some(1);
    row.finished_at = Some(2);
    (row.owner, row.child) = (Some(gone.clone()), Some(gone));
    // The supervisor leaves the end open, and only the next run adds it.
    let mut open = row.clone();
    open.finished_at = None;
    let mut running = open.clone();
    running.process_outcome = crate::runner::Outcome::Running;
    for row in [&row, &open, &running] {
        ws.save(LEDGER, &BTreeMap::from([("demo", [row])])).unwrap();
        let before = ws.read(LEDGER).unwrap().unwrap();
        assert!(blocked().contains("run demo once"));
        // The run that would settle it needs the executable.
        host.gone.set(true);
        confirmed(&ws, &host, Action::Install).unwrap();
        assert_eq!(registrations(&ws, &host), ["synthetic", "synthetic"]);
        assert_eq!(ws.read(LEDGER).unwrap().unwrap(), before);
        // The new registration can run the job, so its rollback waits for that.
        host.gone.set(false);
        let error = confirmed(&ws, &host, Action::Rollback).unwrap_err();
        assert!(error.to_string().contains("blocked for demo"), "{error}");
        assert_eq!(registrations(&ws, &host), ["synthetic", "synthetic"]);
        // No run is admitted until an interrupted move is rolled back.
        ws.write(LEDGER, b"{}").unwrap();
        confirmed(&ws, &host, Action::Rollback).unwrap();
        ws.write(LEDGER, before.as_bytes()).unwrap();
        host.gone.set(true);
        host.step.set(0);
        host.crash.set(true);
        // While the confirmed change removes the job.
        host.fault.set(15);
        let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            confirmed(&ws, &host, Action::Install)
        }));
        assert!(stopped.is_err());
        assert!(!host.units.borrow()["demo"].1);
        host.fault.set(0);
        host.crash.set(false);
        assert!(ws.check_recovery().is_err());
        confirmed(&ws, &host, Action::Rollback).unwrap();
        assert_eq!(registrations(&ws, &host), ["pinned", "pinned"]);
        assert_eq!(ws.read(LEDGER).unwrap().unwrap(), before);
        host.gone.set(false);
    }
    // Processes that may live still hold the job without the executable.
    host.gone.set(true);
    for child in [
        Some(crate::identity::Identity::read(std::process::id()).unwrap()),
        None,
    ] {
        let mut row = open.clone();
        row.child = child;
        ws.save(LEDGER, &BTreeMap::from([("demo", [row])])).unwrap();
        blocked();
    }
    host.gone.set(false);

    // A fire just before the lock counts, however long the change takes.
    ws.write(LEDGER, b"{}").unwrap();
    let state = ws.snapshot().unwrap();
    let fire = state
        .jobs
        .get("demo")
        .unwrap()
        .schedule
        .fire(now())
        .unwrap();
    let assess = |since| {
        let history = ws.history().unwrap();
        ws.assess(&host, Action::Install, &[], false, &history, since)
    };
    assert!(assess(now()).is_ok());
    let error = assess(fire + 10).err().unwrap();
    assert!(error.to_string().contains("Retry later"), "{error}");
}

#[test]
fn a_move_shows_and_checks_steps() {
    let steps = r#"steps = [{id = "one", program = {command = "fixture", env = {KEY = "x"}}, skipUnchanged = {paths = ["in"]}}]"#;
    let (tmp, ws, host) =
        pinned_with(|jobs| jobs.replace(r#"program = {command = "fixture"}"#, steps));
    let plan = ws.change(&host, Action::Install, &[], None, false).unwrap();
    assert_eq!(plan.steps["demo"].len(), 1);
    assert_eq!(plan.environment_keys["demo"], ["KEY"]);
    std::os::unix::fs::symlink("/", tmp.path().join("in")).unwrap();
    let error = confirmed(&ws, &host, Action::Install).unwrap_err();
    assert!(format!("{error:#}").contains("step one"), "{error:#}");
    assert_eq!(registrations(&ws, &host), ["pinned", "pinned"]);
}

#[test]
fn a_move_names_what_a_new_registration_restarts() {
    let warning = |mode, interval, load| {
        restart_warning(
            &serde_json::from_value(serde_json::json!({
                "hour": 1, "minute": 2, "recoveryMode": mode,
                "recoveryIntervalSeconds": interval, "runAtLoad": load
            }))
            .unwrap(),
        )
        .unwrap_or_default()
    };
    // Admission can still skip it, for example after an interrupted run.
    assert!(warning("repeat", 60, true).contains("starts at most once"));
    assert!(warning("repeat", 0, true).contains("starts at most once"));
    assert!(warning("repeat", 60, true).contains("interval starts again"));
    assert!(!warning("repeat", 0, true).contains("interval"));
    assert!(warning("repeat", 60, false).contains("interval starts again"));
    assert!(warning("missedFire", 60, true).contains("without the recovery interval"));
    assert_eq!(warning("missedFire", 60, false), "");
    assert_eq!(warning("repeat", 0, false), "");
}

#[test]
fn only_the_zone_of_the_system_is_trusted() {
    let same = |tz: &str, link: Option<&str>| names_zone(tz.as_ref(), link.map(Into::into));
    let seoul = Some("/var/db/timezone/zoneinfo/Asia/Seoul");
    assert!(same("Asia/Seoul", seoul));
    assert!(same(
        ":Asia/Seoul",
        Some("../usr/share/zoneinfo/Asia/Seoul")
    ));
    assert!(!same("UTC", seoul));
    assert!(!same("Seoul", seoul));
    assert!(!same("", seoul));
    assert!(!same("Asia/Seoul", None));
}

#[test]
fn a_move_asks_the_scheduler_for_the_next_fire() {
    let (_tmp, ws, host) = pinned_fixture();
    // By the calendar of ajob no fire is near. The scheduler knows better.
    let check = |action| {
        for (next, expected) in [
            (now() + 50, "by its timer. Retry later"),
            (now() - 1, "by its timer. Retry later"),
            (0, "no next fire"),
        ] {
            host.next.set(Some(next));
            let error = confirmed(&ws, &host, action).unwrap_err();
            assert!(format!("{error:#}").contains(expected), "{error:#}");
        }
        host.next.set(Some(now() + 70));
        confirmed(&ws, &host, action).unwrap();
    };
    check(Action::Install);
    assert_eq!(registrations(&ws, &host), ["synthetic", "synthetic"]);
    check(Action::Rollback);
    assert_eq!(registrations(&ws, &host), ["pinned", "pinned"]);
}

#[test]
fn a_fire_is_a_full_minute_away() {
    assert!(fires_soon(100, 100 - FIRES));
    assert!(!fires_soon(101, 100 - FIRES));
    assert!(fires_soon(99, 100));
}

#[test]
fn a_timer_that_was_stopped_by_hand_is_not_asked() {
    let (_tmp, ws, host) = pinned_fixture();
    host.units.borrow_mut().get_mut("demo").unwrap().1 = false;
    let error = confirmed(&ws, &host, Action::Install).unwrap_err();
    assert!(error.to_string().contains("registration drift"), "{error}");
    host.units.borrow_mut().get_mut("demo").unwrap().1 = true;

    confirmed(&ws, &host, Action::Install).unwrap();
    *host.units.borrow_mut().get_mut("demo").unwrap() = (false, false);
    confirmed(&ws, &host, Action::Rollback).unwrap();
    assert_eq!(registrations(&ws, &host), ["pinned", "pinned"]);
}

#[test]
fn a_move_that_takes_too_long_is_undone() {
    // The guard comes last, so its turn tests the check after the last one.
    for (slow, registered) in [
        ("demo", vec!["demo", "demo"]),
        ("guard", vec!["demo", "guard", "guard", "demo"]),
    ] {
        let (_tmp, ws, host) = pinned_fixture();
        host.slow.set(slow);
        let error = confirmed(&ws, &host, Action::Install).unwrap_err();
        crate::runner::AHEAD.set(0);
        assert!(
            format!("{error:#}").contains("more than 60 seconds"),
            "{error:#}"
        );
        assert_eq!(*host.registered.borrow(), registered);
        assert_eq!(registrations(&ws, &host), ["pinned", "pinned"]);
        // A completed move is rolled back however long that takes.
        confirmed(&ws, &host, Action::Install).unwrap();
        host.slow.set(slow);
        confirmed(&ws, &host, Action::Rollback).unwrap();
        crate::runner::AHEAD.set(0);
        assert_eq!(registrations(&ws, &host), ["pinned", "pinned"]);
    }
}

#[test]
fn a_move_counts_the_time_of_its_last_write() {
    for write in 1.. {
        let (_tmp, ws, host) = pinned_fixture();
        let plan = ws.change(&host, Action::Install, &[], None, false).unwrap();
        ws.stall.set(true);
        ws.interrupt_after.set(write);
        let confirm = Some(plan.fingerprint.as_str());
        let result = ws.change(&host, Action::Install, &[], confirm, false);
        let stalled = crate::runner::AHEAD.take() > 0;
        assert_eq!(result.is_err(), stalled, "{write}");
        if !stalled {
            // The journal three times, the state, the inventory and the journal.
            assert_eq!(write, 7);
            assert_eq!(registrations(&ws, &host), ["synthetic", "synthetic"]);
            break;
        }
        let error = format!("{:#}", result.err().unwrap());
        assert!(error.contains("more than 60 seconds"), "{write}: {error}");
        assert_eq!(registrations(&ws, &host), ["pinned", "pinned"], "{write}");
        assert_eq!(ws.history().unwrap().len(), 1, "{write}");
    }
}

#[test]
fn a_late_move_is_never_complete_when_ajob_stops() {
    let mut stops = 0;
    for write in 1.. {
        let (_tmp, ws, host) = pinned_fixture();
        let plan = ws.change(&host, Action::Install, &[], None, false).unwrap();
        host.slow.set("guard");
        ws.interrupt_after.set(write);
        let confirm = Some(plan.fingerprint.as_str());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            ws.change(&host, Action::Install, &[], confirm, false)
        }));
        ws.interrupt_after.set(0);
        host.slow.set("");
        crate::runner::AHEAD.set(0);
        if let Some(change) = ws.history().unwrap().get(1) {
            stops += 1;
            assert!(!change.applied, "{write}");
            confirmed(&ws, &host, Action::Rollback).unwrap();
        }
        assert_eq!(registrations(&ws, &host), ["pinned", "pinned"], "{write}");
        if let Ok(result) = result {
            assert!(result.is_err());
            break;
        }
    }
    assert!(stops > 5, "{stops}");
}

#[test]
fn every_preview_names_the_jobs_that_it_registers_again() {
    let (_tmp, ws, host) = pinned_with(|jobs| {
        let jobs = jobs.replace("minute = 3", "minute = 3, runAtLoad = true");
        let second = jobs.replace("schema = 2", "").replace("demo", "later");
        format!("{jobs}{second}")
    });
    // What a preview warns about has to be what the change then registers.
    let compare = |action, at: &str| {
        let plan = ws.change(&host, action, &[], None, false).unwrap();
        let warned: Vec<_> = plan
            .warnings
            .iter()
            .filter(|(_, all)| all.iter().any(|w| w.contains("registered again")))
            .map(|(id, _)| id.clone())
            .collect();
        host.registered.take();
        confirmed(&ws, &host, action).unwrap();
        let mut registered = host.registered.take();
        registered.sort();
        let mut units: Vec<_> = plan.units.iter().map(|u| u.id.clone()).collect();
        units.sort();
        assert_eq!(units, registered, "{at}");
        // An ajob outside the Suite cannot tell which version they name.
        let moves: Vec<_> = plan.moves.into_keys().collect();
        if host.standalone.get() {
            assert!(moves.is_empty(), "{at}: {moves:?}");
        } else {
            assert_eq!(moves, registered, "{at}");
        }
        registered.retain(|id| id != "guard");
        assert_eq!(warned, registered, "{at}");
        warned.len()
    };
    assert_eq!(compare(Action::Install, "move"), 2);
    assert_eq!(compare(Action::Rollback, "rollback"), 2);

    let mut counts = std::collections::BTreeSet::new();
    // Stop at each host call, then after each write.
    for write in [false, true] {
        for index in 1.. {
            let plan = ws.change(&host, Action::Install, &[], None, false).unwrap();
            host.step.set(0);
            host.crash.set(true);
            if write {
                ws.interrupt_after.set(index);
            } else {
                host.fault.set(index);
            }
            let confirm = Some(plan.fingerprint.as_str());
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                ws.change(&host, Action::Install, &[], confirm, false)
            }));
            host.fault.set(0);
            ws.interrupt_after.set(0);
            let history = ws.history().unwrap();
            if history.len() == 2 {
                // An ajob outside the Suite can recover the move, with the same warnings.
                host.standalone.set(!history[1].applied && index % 2 == 0);
                let at = format!("write {write}, stop {index}");
                counts.insert(compare(Action::Rollback, &at));
                host.standalone.set(false);
            }
            assert_eq!(registrations(&ws, &host), ["pinned"; 3]);
            if result.is_ok() {
                break;
            }
            assert!(index < 80);
        }
    }
    assert_eq!(counts, std::collections::BTreeSet::from([0, 1, 2]));
}

#[test]
fn a_move_can_fail_or_stop_at_every_step() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Stop {
        Error,
        Crash,
        Write,
    }
    let case = |action, stop| {
        for index in 1.. {
            let (tmp, ws, host) = pinned_fixture();
            if action == Action::Rollback {
                confirmed(&ws, &host, Action::Install).unwrap();
            }
            host.step.set(0);
            host.crash.set(stop == Stop::Crash);
            if stop == Stop::Write {
                ws.interrupt_after.set(index);
            } else {
                host.fault.set(index);
            }
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                confirmed(&ws, &host, action)
            }));
            let finished = matches!(result, Ok(Ok(())));
            drop(ws);
            host.fault.set(0);
            let ws = Workspace::lock(tmp.path()).unwrap();
            let history = ws.history().unwrap();
            let at = format!("{action:?} {stop:?} {index}");
            if !finished && stop == Stop::Error && action == Action::Install {
                // The failed move has already restored the old registrations.
                assert_eq!(history.len(), 1, "{at}");
            }
            if history.len() == 2 {
                // An interrupted move needs no old executable to recover.
                host.gone.set(!history[1].applied);
                confirmed(&ws, &host, Action::Rollback).unwrap();
            }
            assert_eq!(registrations(&ws, &host), ["pinned", "pinned"], "{at}");
            if finished {
                assert!(index > 4, "{at}");
                return;
            }
            assert!(index < 80, "{at}");
        }
    };
    std::thread::scope(|scope| {
        for action in [Action::Install, Action::Rollback] {
            for stop in [Stop::Error, Stop::Crash, Stop::Write] {
                scope.spawn(move || case(action, stop));
            }
        }
    });
}

#[test]
fn live_workspace_publication_can_stop_at_each_write() {
    for action in [Action::Install, Action::Rollback] {
        for index in 1..12 {
            let (tmp, ws) = live_fixture();
            let host = MemoryHost::default();
            if action == Action::Rollback {
                confirmed(&ws, &host, Action::Install).unwrap();
            }
            ws.interrupt_after.set(index);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                confirmed(&ws, &host, action).unwrap()
            }));
            drop(ws);
            finish_live_recovery(&tmp, &host);
            if result.is_ok() {
                break;
            }
            let name = result.unwrap_err().downcast::<String>().unwrap();
            assert!([STATE, RECOVERY, SCHEDULER].contains(&name.as_str()));
            assert!(index < 11);
        }
    }
}

#[test]
fn single_program_wire_compatibility() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fs::create_dir(root.join(".ajob"))?;
    fs::write(root.join(SCHEDULER), r#"{"units":[]}"#)?;
    let jobs: Jobs = serde_json::from_str(include_str!("../../../../tests/fixtures/jobs.json"))?;
    fs::write(root.join(JOBS), toml::to_string(&jobs)?)?;
    let workspace = Workspace::lock(root)?;
    let (snapshot, mut plan) =
        workspace.assess(&Simulated, Action::Install, &[], false, &[], now())?;
    assert_eq!(plan.selected, ["sample"]);
    // Keep the original fingerprint inputs and order. Only the temporary
    // workspace path varies, so compare the plan bytes with that digest removed.
    let fingerprint = std::mem::take(&mut plan.fingerprint);
    assert_eq!(
        fingerprint,
        digest(&(
            workspace.root(),
            &plan,
            Vec::<String>::new(),
            &snapshot.files,
            &snapshot.evidence,
            None::<String>,
            None::<String>,
            None::<String>,
            false
        ))?
    );
    // Captured on c9c485b before adding step declarations.
    assert_eq!(
        digest(&plan)?,
        "c2b7e4ffdb84cccc164a27a0cc590acafb177bd2ec8c8c7d88fb619622572e31"
    );
    assert_eq!(
        digest(&jobs)?,
        "80926889929859f4f65ddd6f2b6f2cf4c3cdfb1341e6df4b5fa69c43e88f8612"
    );
    assert_eq!(
        digest(&snapshot.files.jobs)?,
        "89a1e5848da45f9d855c03f500517bf5a5bf4517d15d3b56c04ba52118588cd7"
    );
    let original = r#"{"requestId":"r","runId":"run","source":"manual","jobRevision":"rev","scheduledFireAt":10,"admittedAt":11,"startedAt":12,"finishedAt":13,"processOutcome":"exited","exitCode":0,"verificationOutcome":"notRequested","ledgerRecorded":true,"coalescedInto":null,"owner":null,"child":null}"#;
    let receipt: crate::Receipt = serde_json::from_str(original)?;
    assert_eq!(serde_json::to_string(&receipt)?, original);
    Ok(())
}

#[test]
fn invalid_steps_refuse_preview_without_writing() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let outside = tempfile::tempdir()?;
    let root = temp.path();
    fs::create_dir(root.join(".ajob"))?;
    fs::create_dir(root.join("data"))?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.path(), root.join("data/link"))?;
    let inventory = r#"{"units":[]}"#;
    fs::write(root.join(SCHEDULER), inventory)?;
    let workspace = Workspace::lock(root)?;
    let header = r#"schema = 2
[[jobs]]
id = "demo"
title = "Fixture"
schedule = { hour = 0, minute = 0 }
logs = { dir = "logs" }
timeoutSeconds = 10
"#;
    let step = r#"[[jobs.steps]]
id = "one"
program = { command = "payload" }
"#;
    let mut invalid = vec![
        String::new(),
        "steps = []".into(),
        "program = { command = 'payload' }\nsteps = []".into(),
        format!("program = {{ command = 'payload' }}\n{step}"),
        format!("{step}{step}"),
        step.replace("one", "guard"),
        step.replace("one", "any/id"),
        step.replace("payload", " "),
    ];
    for option in [
        "onFailure = 'retry'",
        "timeoutSeconds = 0",
        "timeoutSeconds = 11",
        "cooldown = { exitCodes = [42,75], seconds = 1 }",
        "cooldown = { exitCodes = [256], seconds = 1 }",
        "cooldown = { exitCodes = [42], seconds = 0 }",
        "skipUnchanged = { paths = [] }",
        "skipUnchanged = { paths = [''] }",
        "skipUnchanged = { paths = ['/tmp'] }",
        "skipUnchanged = { paths = ['inside/../../escape'] }",
        #[cfg(unix)]
        "skipUnchanged = { paths = ['data/link/missing'] }",
        #[cfg(unix)]
        "skipUnchanged = { paths = ['data/link'] }",
    ] {
        invalid.push(format!("{step}{option}"));
    }
    for payload in invalid {
        let text = format!("{header}{payload}");
        fs::write(root.join(JOBS), &text)?;
        assert!(
            workspace
                .change(&Simulated, Action::Install, &[], None, false)
                .is_err(),
            "{payload}"
        );
        assert_eq!(fs::read_to_string(root.join(JOBS))?, text);
        assert_eq!(fs::read_to_string(root.join(SCHEDULER))?, inventory);
        assert_eq!(fs::read_dir(root.join(".ajob"))?.count(), 2);
        assert_eq!(fs::read_dir(root)?.count(), 2);
        assert_eq!(fs::read_dir(outside.path())?.count(), 0);
    }
    Ok(())
}
