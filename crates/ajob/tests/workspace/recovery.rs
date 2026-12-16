use super::*;

#[test]
fn status_requires_fresh_matching_health_and_surfaces_drift() {
    let f = external();
    f.apply(&["install"]);
    f.reject(&["doctor"]);
    let receipt = f.call(&["run", "sample"]);
    assert_eq!(receipt["processOutcome"], "exited");
    assert_eq!(receipt["exitCode"], 0);
    assert_eq!(receipt["verificationOutcome"], "notRequested");
    assert_eq!(receipt["ledgerRecorded"], true);
    assert_eq!(f.read("marker").trim(), "unset");
    assert!(!f.read(RECEIPTS).contains(SECRET));
    let mut scheduler = f.json(SCHEDULER);
    scheduler["health"] = json!({"sample":"other-run"});
    f.put(SCHEDULER, scheduler.clone());
    f.reject(&["doctor"]);
    scheduler["health"]["sample"] = receipt["runId"].clone();
    f.put(SCHEDULER, scheduler.clone());
    let report = f.call(&["doctor"]);
    assert_eq!(report["confirmed"]["sample"], "healthy");
    assert!(report["deferred"]["calendar-sync"].is_string());
    scheduler["units"][0]["contents"] = json!("drift");
    scheduler["units"][1]["active"] = json!(false);
    f.put(SCHEDULER, scheduler);
    f.reject(&["doctor"]);
    f.reject(&["exec", "sample"]);
    f.reject(&["tick"]);
    let report = f.call(&["status"]);
    assert!(report["drift"]["sample"].is_string());
    assert!(report["drift"]["guard"].is_string());
    assert_eq!(f.read("counter"), "ran\n");
}

#[test]
fn previous_success_and_baseline_suppress_the_first_guard_tick() {
    for seed in [
        json!({"lastSuccessAt":4000000000u64,"lastSuccessFireAt":3999999999u64}),
        json!({"installBaselineAt":4000000000u64}),
    ] {
        let f = external();
        f.put(".ajob/state.json", json!({"sample":seed}));
        f.apply(&["install"]);
        assert_eq!(f.call(&["tick"]), json!([]));
        assert!(!f.root().join("counter").exists());
    }
}

#[test]
fn guard_recovers_a_missed_fire_and_does_not_repeat_a_success() {
    let f = external();
    f.put(
        ".ajob/state.json",
        json!({"sample":{"installBaselineAt":1}}),
    );
    f.apply(&["install"]);
    let tick = f.call(&["tick"]);
    assert_eq!(tick[0]["source"], "recovery");
    assert_eq!(
        tick[0]["scheduledFireAt"],
        f.json(".ajob/state.json")["sample"]["lastSuccessFireAt"]
    );
    assert_eq!(f.call(&["tick"]), json!([]));
    assert_eq!(f.read("counter"), "ran\n");
}

#[test]
fn failed_guard_execution_preserves_the_previous_success() {
    let f = external();
    let mut jobs: ajob_core::Jobs = toml::from_str(&f.read(JOBS)).unwrap();
    jobs.jobs[0].program.as_mut().unwrap().args = vec!["-c".into(), "exit 42".into()];
    f.write(JOBS, &toml::to_string(&jobs).unwrap());
    let mut scheduler = f.json(SCHEDULER);
    for unit in scheduler["units"].as_array_mut().unwrap() {
        unit["observed"] = json!(jobs.jobs[0]);
    }
    f.put(SCHEDULER, scheduler);
    f.put(
        ".ajob/state.json",
        json!({"sample":{"lastSuccessAt":20,"lastSuccessFireAt":10}}),
    );
    f.apply(&["install"]);
    let result = f.command(&["tick"]).output().unwrap();
    assert!(!result.status.success());
    let rows = output(result);
    assert_eq!(rows[0]["exitCode"], 42);
    let state = f.json(".ajob/state.json");
    assert_eq!(state["sample"]["lastSuccessAt"], 20);
    assert_eq!(state["sample"]["lastSuccessFireAt"], 10);
    assert_eq!(state["sample"]["lastExitCode"], 42);
}

#[test]
fn tick_reports_a_blocked_job_and_still_recovers_the_next_job() {
    let f = standalone("/usr/bin/true");
    let mut jobs: ajob_core::Jobs = toml::from_str(&f.read(JOBS)).unwrap();
    let first = &mut jobs.jobs[0];
    first.id = "blocked".into();
    first.schedule.recovery_mode = ajob_core::Mode::MissedFire;
    let mut second = first.clone();
    second.id = "ready".into();
    jobs.jobs.push(second);
    f.write(JOBS, &toml::to_string(&jobs).unwrap());
    f.apply(&["install"]);

    // Simulate a launcher that never published the first job's exit.
    let mut pending = f.call(&["run", "blocked"]);
    pending["processOutcome"] = json!("running");
    pending["ledgerRecorded"] = json!(false);
    pending["finishedAt"] = Value::Null;
    pending["exitCode"] = Value::Null;
    f.put(RECEIPTS, json!({"blocked":[pending]}));
    f.put(".ajob/state.json", json!({"blocked":{}, "ready":{}}));

    let out = f.command(&["tick"]).output().unwrap();
    assert!(!out.status.success());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        error.contains("blocked") && error.contains("active or interrupted job"),
        "{error}"
    );
    let rows = output(out);
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["source"], "recovery");
    assert_eq!(rows[0]["exitCode"], 0);
    let ledger = f.json(RECEIPTS);
    assert_eq!(ledger["ready"][0], rows[0]);
    assert_eq!(ledger["blocked"][0]["processOutcome"], "interrupted");
    assert_eq!(ledger["blocked"][0]["runId"], pending["runId"]);
    assert_eq!(ledger["blocked"][1]["coalescedInto"], pending["runId"]);
    assert!(ledger["blocked"][1]["child"].is_null());
}

#[test]
fn failed_recovery_waits_for_the_declared_interval() {
    let f = standalone("/usr/bin/false");
    let mut jobs: ajob_core::Jobs = toml::from_str(&f.read(JOBS)).unwrap();
    let schedule = &mut jobs.jobs[0].schedule;
    schedule.recovery_mode = ajob_core::Mode::MissedFire;
    schedule.recovery_interval_seconds = 3600;
    f.write(JOBS, &toml::to_string(&jobs).unwrap());
    f.put(".ajob/state.json", json!({"explicit":{}}));
    f.apply(&["install"]);

    let first = f.command(&["tick"]).output().unwrap();
    assert!(!first.status.success());
    assert!(String::from_utf8_lossy(&first.stderr).contains("explicit"));
    assert_eq!(output(first)[0]["exitCode"], 1);
    let ledger = f.read(RECEIPTS);
    assert_eq!(f.call(&["tick"]), json!([]));
    assert_eq!(f.read(RECEIPTS), ledger);

    // A terminal receipt reconciled during admission can establish a newer
    // lastRunAt than the guard saw when it scanned for due work.
    let mut pending = f.json(RECEIPTS);
    pending["explicit"][0]["ledgerRecorded"] = json!(false);
    f.put(RECEIPTS, pending);
    f.put(".ajob/state.json", json!({"explicit":{}}));
    let stale = f.command(&["tick"]).output().unwrap();
    assert!(!stale.status.success());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("explicit: recovery interval"));
    assert_eq!(output(stale), json!([]));
    assert_eq!(f.read(RECEIPTS), ledger);

    let mut states = f.json(".ajob/state.json");
    let finished = states["explicit"]["lastRunAt"].as_u64().unwrap();
    states["explicit"]["lastRunAt"] = json!(finished - 3600);
    f.put(".ajob/state.json", states);
    let next = f.command(&["tick"]).output().unwrap();
    assert!(!next.status.success());
    assert_eq!(output(next)[0]["exitCode"], 1);
    assert_eq!(f.json(RECEIPTS)["explicit"].as_array().unwrap().len(), 2);
}
