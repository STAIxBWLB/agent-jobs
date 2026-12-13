use super::*;

fn interrupted_fixture() -> (Fixture, Value) {
    let f = external();
    f.put(".ajob/state.json", json!({"sample":{}}));
    f.apply(&["install"]);
    let mut row = f.call(&["run", "sample"]);
    // Both the launcher and its child have exited, leaving valid native identities.
    assert!(row["owner"]["start"].is_string() && row["child"]["start"].is_string());
    row["finishedAt"] = Value::Null;
    row["exitCode"] = Value::Null;
    row["ledgerRecorded"] = json!(false);
    row["processOutcome"] = json!("running");
    f.put(".ajob/state.json", json!({"sample":{}}));
    f.put(RECEIPTS, json!({"sample":[row]}));
    (f, row)
}

#[test]
fn interrupted_fire_is_held_until_a_manual_run_after_confirmed_exit() {
    let (f, old) = interrupted_fixture();
    let denied = outcome(&f, &["exec", "sample"], "interrupted");
    assert_eq!(denied["coalescedInto"], old["runId"]);
    f.reject(&["tick"]);
    let interrupted = f.json(RECEIPTS)["sample"][0].clone();
    assert_eq!(interrupted["processOutcome"], "interrupted");
    assert_eq!(interrupted["ledgerRecorded"], false);
    assert!(interrupted["finishedAt"].is_number());
    assert_eq!(f.read("counter"), "ran\n");

    // Fill the remainder with completed skips. The initial interruption
    // survives eviction pressure even though the native processes have gone.
    let mut rows = vec![interrupted.clone()];
    for n in 1..100 {
        let mut skip = denied.clone();
        skip["runId"] = json!(format!("skip-{n}"));
        rows.push(skip);
    }
    f.put(RECEIPTS, json!({"sample":rows}));
    outcome(&f, &["exec", "sample"], "interrupted");
    assert_eq!(f.json(RECEIPTS)["sample"][0], interrupted);
    assert_eq!(f.call(&["run", "sample"])["exitCode"], 0);
    assert_eq!(f.json(RECEIPTS)["sample"][0]["ledgerRecorded"], true);
    assert_eq!(f.read("counter"), "ran\nran\n");
    assert_eq!(f.call(&["tick"]), json!([]));
}

#[test]
fn missing_or_unknown_identity_blocks_manual_replay() {
    let (f, old) = interrupted_fixture();
    for key in ["child", "owner"] {
        for identity in [
            Value::Null,
            json!({"pid":123,"start":""}),
            json!({"pid":0,"start":"unknown"}),
        ] {
            let mut row = old.clone();
            row[key] = identity;
            f.put(RECEIPTS, json!({"sample":[row]}));
            let held = outcome(&f, &["run", "sample"], "skipped_active");
            assert_eq!(held["coalescedInto"], old["runId"]);
            assert_eq!(f.json(RECEIPTS)["sample"][0]["ledgerRecorded"], false);
        }
    }
    assert_eq!(f.read("counter"), "ran\n");
}

#[test]
fn repeated_skips_keep_execution_evidence_and_explain_missing_child_identity() {
    let (f, mut pending) = interrupted_fixture();
    pending["child"] = Value::Null;
    let mut success = pending.clone();
    success["processOutcome"] = json!("exited");
    success["exitCode"] = json!(0);
    success["finishedAt"] = success["startedAt"].clone();
    success["runId"] = json!("previous-success");
    success["ledgerRecorded"] = json!(true);
    let mut rows = vec![success.clone(), pending.clone()];
    for i in 2..100 {
        let mut skip = success.clone();
        skip["processOutcome"] = json!("skipped_active");
        skip["runId"] = json!(format!("skip-{i}"));
        skip["coalescedInto"] = pending["runId"].clone();
        skip["exitCode"] = Value::Null;
        skip["startedAt"] = Value::Null;
        rows.push(skip);
    }
    f.put(RECEIPTS, json!({"sample":rows}));
    for args in [&["run", "sample"][..], &["tick"], &["rollback"]] {
        let out = f.command(args).output().unwrap();
        check_redaction(&out);
        assert!(!out.status.success());
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(
            error.contains("child identity")
                && error.contains("logs")
                && error.contains("ajob cannot clear this hold")
                && !error.contains("before retrying"),
            "{error}"
        );
    }
    let history = f.json(RECEIPTS);
    let kept = history["sample"].as_array().unwrap();
    assert_eq!(kept.len(), 100);
    assert_eq!(kept[0], success);
    assert_eq!(kept[1]["runId"], pending["runId"]);
    assert_eq!(kept[1]["ledgerRecorded"], false);
    assert_eq!(kept[2]["runId"], "skip-4");
    assert_eq!(f.read("counter"), "ran\n");
}

#[test]
fn a_finished_interruption_does_not_mask_a_later_ownership_hold() {
    let (f, _) = interrupted_fixture();
    outcome(&f, &["exec", "sample"], "interrupted");
    let gone = f.json(RECEIPTS)["sample"][0].clone();
    assert!(gone["finishedAt"].is_number());
    let mut pending = gone.clone();
    pending["runId"] = json!("later");
    for field in ["owner", "child", "finishedAt"] {
        let mut uncertain = pending.clone();
        uncertain[field] = Value::Null;
        f.put(RECEIPTS, json!({"sample":[gone, uncertain]}));
        f.reject(&["rollback"]);
        for action in ["install", "start"] {
            assert_eq!(
                f.call(&[action])["excluded"]["sample"],
                "active or interrupted run"
            );
        }
    }

    f.put(RECEIPTS, json!({"sample":[gone]}));
    assert_eq!(f.apply(&["rollback"])["applied"], true);
    for action in ["install", "start"] {
        assert_eq!(f.call(&[action])["selected"], json!(["sample"]));
    }
}
