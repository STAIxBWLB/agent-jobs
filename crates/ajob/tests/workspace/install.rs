use super::*;

#[test]
fn explicit_install_is_repeatable() {
    let f = external();
    assert_eq!(f.apply(&["install"])["applied"], true);
    let active = f.read(SCHEDULER);
    assert_eq!(f.apply(&["install"])["applied"], false);
    assert_eq!(active, f.read(SCHEDULER));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for file in [".ajob/state.json", ".ajob/recovery.json"] {
            assert_eq!(
                fs::metadata(f.root().join(file))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }
}

#[test]
fn invalid_schema_schedule_or_id_is_rejected() {
    let f = Fixture::new();
    let original = f.json(MARU);
    for (field, value) in [
        ("/schema", json!(1)),
        ("/schema", json!(3)),
        ("/jobs/0/id", json!("../outside")),
        ("/jobs/0/id", json!("paused")),
        ("/jobs/0/schedule/hour", json!(24)),
        ("/jobs/0/schedule/minute", json!(60)),
        ("/jobs/0/schedule/daysOfWeek", json!([1, 1])),
        ("/jobs/0/schedule/daysOfWeek", json!([7])),
        ("/jobs/0/schedule/recoveryIntervalSeconds", json!(0)),
    ] {
        let mut v = original.clone();
        *v.pointer_mut(field).unwrap() = value;
        f.put(MARU, v);
        f.reject(IMPORT);
    }
}

#[test]
fn install_and_start_bind_confirmation_to_action_declaration_and_workspace() {
    let f = standalone("/usr/bin/false");
    let other = standalone("/usr/bin/false");
    let plan = f.call(&["install"]);
    let hash = plan["fingerprint"].as_str().unwrap();
    let args = ["install", "--confirm", hash];
    other.reject(&args);
    f.reject(&["start", "--confirm", hash]);
    f.write(JOBS, &f.read(JOBS).replace("Explicit schedule", "Edited"));
    f.reject(&args);
    assert_eq!(f.json(SCHEDULER)["units"], json!([]));
    assert_eq!(f.apply(&["start"])["selected"], json!(["explicit"]));
    let out = f.command(&["exec", "explicit"]).output().unwrap();
    assert!(!out.status.success());
    let receipt = output(out);
    assert_eq!(receipt["processOutcome"], "exited");
    assert_eq!(receipt["exitCode"], 1);
    assert_eq!(receipt["source"], "calendar");
    assert!(f.json(".ajob/state.json")["explicit"]["lastSuccessAt"].is_null());
}

#[test]
fn disabled_retired_and_legacy_ids_cannot_enter_through_install_or_start() {
    for change in ["enabled = false", "retired = true", ""] {
        let f = standalone("/usr/bin/true");
        let id = if change.is_empty() {
            "paused"
        } else {
            "explicit"
        };
        let jobs = f
            .read(JOBS)
            .replace("explicit", id)
            .replace("[[jobs]]", &format!("[[jobs]]\n{change}"));
        f.write(JOBS, &jobs);
        for command in ["install", "start"] {
            assert_eq!(f.apply(&[command])["selected"], json!([]));
        }
        f.reject(&["run", id]);
        f.reject(&["exec", id]);
        assert_eq!(f.json(SCHEDULER)["units"], json!([]));
    }
}

#[test]
fn external_ownership_requires_the_exact_declared_units_and_no_drift_on_rollback() {
    let f = external();
    let original = f.json(SCHEDULER);
    let mut changed = original.clone();
    changed["units"][1]["label"] = json!("other");
    f.put(SCHEDULER, changed);
    assert_eq!(f.call(&["install"])["selected"], json!([]));
    f.put(SCHEDULER, original);
    f.apply(&["install"]);
    let plan = f.call(&["rollback"]);
    assert_eq!(plan["selected"], json!(["sample"]));
    let mut now = f.json(SCHEDULER);
    now["units"][0]["disabled"] = json!(true);
    f.put(SCHEDULER, now.clone());
    f.reject(&[
        "rollback",
        "--confirm",
        plan["fingerprint"].as_str().unwrap(),
    ]);
    assert_eq!(f.json(SCHEDULER), now);
}

#[test]
fn edited_declaration_explains_how_to_restore_then_reinstall() {
    let f = standalone("/usr/bin/true");
    let original = f.read(JOBS);
    let edited = original.replace("Explicit schedule", "Edited");
    f.apply(&["install"]);
    f.write(JOBS, &edited);
    let check = |message: &str| {
        assert!(
            message.contains("restore the installed declaration")
                && message.contains("roll back")
                && message.contains("edit and reinstall"),
            "{message}"
        );
    };
    for args in [&["exec", "explicit"][..], &["rollback"]] {
        let out = f.command(args).output().unwrap();
        assert!(!out.status.success());
        check_redaction(&out);
        check(&String::from_utf8_lossy(&out.stderr));
    }
    let preview = f.call(&["install"]);
    check(preview["excluded"]["explicit"].as_str().unwrap());
    assert_eq!(preview["selected"], json!([]));
    f.write(JOBS, &original);
    f.apply(&["rollback"]);
    f.write(JOBS, &edited);
    assert_eq!(f.apply(&["install"])["applied"], true);
    assert_eq!(f.call(&["exec", "explicit"])["exitCode"], 0);
}

#[test]
fn every_per_job_validation_error_identifies_the_job_and_redacts_references() {
    let f = standalone("payload");
    let good = f.read(JOBS);
    let duplicate = format!("{good}{}", good.trim_start_matches("schema = 2"));
    for (invalid, id, reason) in [
        (good.replace("explicit", "bad.id"), "bad.id", "invalid"),
        (duplicate, "explicit", "duplicate"),
        (good.replace("explicit", "guard"), "guard", "reserved"),
        (good.replace("payload", " "), "explicit", "missing program"),
        (
            good.replace("agentId", "externalGuard"),
            "explicit",
            "explicit owner",
        ),
        (
            good.replace("hour = 0", "hour = 24"),
            "explicit",
            "schedule",
        ),
        (
            good.replace("[[jobs]]", "[[jobs]]\ntimeoutSeconds = 0"),
            "explicit",
            "timeoutSeconds",
        ),
        (
            good.replace(
                "command =",
                &format!("secretEnv = {{ KEY = '{SECRET}#bad field' }}, command ="),
            ),
            "explicit",
            "secret binding",
        ),
        (
            good.replace(
                "recoveryIntervalSeconds = 60",
                "recoveryMode = 'missedFire'",
            ),
            "explicit",
            "positive interval",
        ),
    ] {
        f.write(JOBS, &invalid);
        let out = f.command(&["install"]).output().unwrap();
        check_redaction(&out);
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && error.contains(id) && error.contains(reason),
            "{id} {reason}: {error}"
        );
    }
    f.write(JOBS, &format!("{good}timeoutSeconds = '{SECRET}'"));
    let out = f.command(&["install"]).output().unwrap();
    check_redaction(&out);
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid .ajob/jobs.toml"));
}
