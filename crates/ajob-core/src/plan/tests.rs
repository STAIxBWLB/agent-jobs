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
