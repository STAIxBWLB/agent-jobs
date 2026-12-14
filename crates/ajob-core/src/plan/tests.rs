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
        legacy.jobs[0].program.args = vec!["-c".into(), "true".into()];
        legacy.jobs[0].program.env.clear();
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
        let ran = crate::tick(&root, &Simulated).unwrap();
        assert_eq!(ran.len(), 1);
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
