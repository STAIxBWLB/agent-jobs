//! Each part of a diagnosis has its own evidence. Every negative control below
//! starts from the same verified fire and breaks one condition.
use super::*;

const LEDGER_STATE: &str = ".ajob/state.json";

/// The diagnosis, after checking that the flag changes nothing else.
fn diagnose(f: &Fixture) -> Value {
    let before = f.durable();
    let mut diagnosis = Value::Null;
    for command in ["status", "doctor"] {
        let plain = f.command(&[command]).output().unwrap();
        for _ in 0..2 {
            let full = f.command(&[command, "--diagnose"]).output().unwrap();
            assert_eq!(full.status.code(), plain.status.code());
            let mut full = output(full);
            diagnosis = full.as_object_mut().unwrap().remove("diagnosis").unwrap();
            let plain: Value = serde_json::from_slice(&plain.stdout).unwrap();
            assert!(plain.get("diagnosis").is_none());
            assert_eq!(full, plain);
        }
    }
    assert_eq!(f.durable(), before);
    diagnosis
}

fn installed() -> Fixture {
    let f = standalone("/usr/bin/true");
    f.apply(&["install"]);
    f
}

fn verified() -> (Fixture, Value, Value) {
    let f = installed();
    let row = f.call(&["exec", "explicit"]);
    let state = f.json(LEDGER_STATE);
    let found = &diagnose(&f)["explicit"];
    assert_eq!(found["inventory"], "aligned");
    assert_eq!(
        found["fire"],
        json!({
            "dueAt": row["scheduledFireAt"], "outcome": "exited",
            "source": "calendar", "runId": row["runId"],
        })
    );
    assert_eq!(found["verification"]["state"], "verified");
    assert_eq!(found["verification"]["verificationOutcome"], "notRequested");
    let stored = f.json(RECEIPTS)["explicit"][0].clone();
    (f, stored, state)
}

#[test]
fn aligned_timer_or_manual_run_alone_is_unknown() {
    let f = installed();
    for manual in [false, true] {
        if manual {
            f.call(&["run", "explicit"]);
        }
        let all = diagnose(&f);
        let found = &all["explicit"];
        assert_eq!(found["inventory"], "aligned");
        assert!(found["fire"]["dueAt"].is_number());
        assert_eq!(found["fire"]["outcome"], "unknown");
        assert!(found["fire"].get("runId").is_none());
        assert_eq!(found["verification"]["state"], "unknown");
        assert_eq!(found["verification"]["reason"], "no scheduled receipt");
        // Awaiting import, so ajob has no registration or declaration for it.
        assert_eq!(all["sample"]["inventory"], "unregistered");
        assert_eq!(
            all["sample"]["verification"]["reason"],
            "no current declaration"
        );
    }
}

#[test]
fn a_declaration_before_its_first_install_is_unregistered() {
    let f = standalone("/usr/bin/true");
    let found = &diagnose(&f)["explicit"];
    assert_eq!(found["inventory"], "unregistered");
    assert_eq!(found["verification"]["state"], "unknown");
    // The existing report is unchanged and still lists the missing unit.
    assert_eq!(
        f.call(&["status"])["drift"]["explicit"],
        "missing, duplicate or mismatched unit"
    );
}

#[test]
fn a_unit_owned_by_another_scheduler_is_unregistered() {
    let f = external();
    assert_eq!(diagnose(&f)["sample"]["inventory"], "unregistered");
    // The existing report still lists the unit that ajob does not own.
    assert_eq!(
        f.call(&["status"])["drift"]["sample"],
        "missing, duplicate or mismatched unit"
    );
}

#[test]
fn each_broken_condition_prevents_verification() {
    let (f, row, state) = verified();
    let fire = row["scheduledFireAt"].as_u64().unwrap();
    for (key, value, outcome, expected) in [
        ("scheduledFireAt", json!(fire - 86400), "unknown", "unknown"),
        ("scheduledFireAt", Value::Null, "unknown", "unknown"),
        ("source", json!("manual"), "unknown", "unknown"),
        ("jobRevision", json!("stale"), "exited", "unknown"),
        ("ledgerRecorded", json!(false), "exited", "unknown"),
        ("finishedAt", Value::Null, "exited", "unknown"),
        ("exitCode", json!(1), "exited", "failed"),
        ("exitCode", Value::Null, "exited", "failed"),
        ("processOutcome", json!("failed"), "failed", "failed"),
        ("processOutcome", json!("timed_out"), "timed_out", "failed"),
        ("processOutcome", json!("deferred"), "deferred", "unknown"),
        (
            "processOutcome",
            json!("deduplicated"),
            "deduplicated",
            "unknown",
        ),
        (
            "processOutcome",
            json!("interrupted"),
            "interrupted",
            "unknown",
        ),
        (
            "processOutcome",
            json!("cooling_down"),
            "cooling_down",
            "unknown",
        ),
        // The launcher has exited, so this copy reads as interrupted.
        ("processOutcome", json!("running"), "interrupted", "unknown"),
    ] {
        let mut broken = row.clone();
        broken[key] = value.clone();
        f.put(RECEIPTS, json!({"explicit":[broken]}));
        let found = &diagnose(&f)["explicit"];
        assert_eq!(found["inventory"], "aligned", "{key} {value}");
        assert_eq!(found["fire"]["outcome"], outcome, "{key} {value}");
        assert_eq!(found["verification"]["state"], expected, "{key} {value}");
    }

    f.put(RECEIPTS, json!({"explicit":[row]}));
    for (key, value) in [
        ("lastSuccessFireAt", json!(fire - 86400)),
        ("lastSuccessAt", json!(1)),
    ] {
        let mut broken = state.clone();
        broken["explicit"][key] = value;
        f.put(LEDGER_STATE, broken);
        let found = &diagnose(&f)["explicit"]["verification"];
        assert_eq!(found["state"], "unknown", "{key}");
        assert_eq!(found["reason"], "receipt and job state disagree");
    }
}

#[test]
fn manual_success_does_not_hide_a_failed_scheduled_run() {
    let (f, row, _) = verified();
    let mut failed = row.clone();
    failed["exitCode"] = json!(1);
    f.put(RECEIPTS, json!({"explicit":[failed]}));
    let manual = f.call(&["run", "explicit"]);
    assert_eq!(manual["exitCode"], 0);
    assert_eq!(manual["scheduledFireAt"], row["scheduledFireAt"]);
    let found = &diagnose(&f)["explicit"];
    assert_eq!(found["fire"]["runId"], row["runId"]);
    assert_eq!(found["verification"]["state"], "failed");
}

#[test]
fn later_requests_for_the_same_fire_keep_its_evidence() {
    let (f, row, _) = verified();
    let mut rows = vec![row.clone()];
    for outcome in ["deduplicated", "skipped_active", "disabled", "interrupted"] {
        let mut skip = row.clone();
        skip["runId"] = json!(outcome);
        skip["processOutcome"] = json!(outcome);
        skip["coalescedInto"] = row["runId"].clone();
        skip["exitCode"] = Value::Null;
        rows.push(skip);
    }
    f.put(RECEIPTS, json!({"explicit":rows}));
    let found = &diagnose(&f)["explicit"];
    assert_eq!(found["fire"]["runId"], row["runId"]);
    assert_eq!(found["verification"]["state"], "verified");

    // A manual success moves the state forward without replacing the receipt.
    f.put(RECEIPTS, json!({"explicit":[row]}));
    f.call(&["run", "explicit"]);
    let found = &diagnose(&f)["explicit"];
    assert_eq!(found["fire"]["runId"], row["runId"]);
    assert_eq!(found["verification"]["state"], "verified");
}

#[test]
fn inventory_and_execution_stay_independent() {
    let (f, row, _) = verified();
    // An unfinished run is reported as drift, although the timer is aligned.
    let mut running = row.clone();
    running["processOutcome"] = json!("running");
    running["finishedAt"] = Value::Null;
    f.put(RECEIPTS, json!({"explicit":[running]}));
    assert_eq!(diagnose(&f)["explicit"]["inventory"], "aligned");
    assert_eq!(
        f.call(&["status"])["drift"]["explicit"],
        "active or incomplete run"
    );

    // Verified evidence does not remove observed drift, and drift does not
    // rewrite the evidence.
    f.put(RECEIPTS, json!({"explicit":[row]}));
    let mut scheduler = f.json(SCHEDULER);
    for unit in scheduler["units"].as_array_mut().unwrap() {
        if unit["id"] == "explicit" {
            unit["contents"] = json!("edited");
        }
    }
    f.put(SCHEDULER, scheduler);
    let found = &diagnose(&f)["explicit"];
    assert_eq!(found["inventory"], "drift");
    assert_eq!(found["verification"]["state"], "verified");
    assert_eq!(
        f.call(&["status"])["drift"]["explicit"],
        "missing, duplicate or mismatched unit"
    );

    // An edited declaration makes both facts stale.
    f.write(JOBS, &f.read(JOBS).replace("Explicit schedule", "Edited"));
    let found = &diagnose(&f)["explicit"];
    assert_eq!(
        found["verification"]["reason"],
        "declaration differs from run"
    );

    // A disabled job has no due fire.
    f.write(
        JOBS,
        &f.read(JOBS)
            .replace("agentId =", "enabled = false\nagentId ="),
    );
    let found = &diagnose(&f)["explicit"];
    assert!(found["fire"].get("dueAt").is_none());
    assert_eq!(found["verification"]["reason"], "no due fire");
}
