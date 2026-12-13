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
        let fire = workspace
            .ledger()
            .unwrap()
            .scheduled_success("sample")
            .unwrap()
            .fire;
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
