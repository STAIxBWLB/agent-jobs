use super::*;

fn seeded_history(f: &Fixture, count: usize) -> Vec<Value> {
    let sample = f.call(&["run", "explicit"]);
    (0..count)
        .map(|i| {
            let mut row = sample.clone();
            row["runId"] = json!(format!("run-{i}"));
            row["requestId"] = json!(format!("request-{i}"));
            row
        })
        .collect()
}

#[test]
fn history_evicts_only_the_oldest_recorded_rows_of_the_admitted_job() {
    let f = standalone("/usr/bin/true");
    f.apply(&["install"]);
    let mut rows = seeded_history(&f, 102);
    rows[0]["ledgerRecorded"] = json!(false);
    let other = rows[10..].to_vec();
    f.put(RECEIPTS, json!({"other":other,"explicit":rows}));
    let new = f.call(&["run", "explicit"]);
    let ledger = f.json(RECEIPTS);
    assert_eq!(ledger["other"], json!(other));
    let kept = ledger["explicit"].as_array().unwrap();
    assert_eq!(kept.len(), 100);
    assert_eq!(kept[0]["runId"], "run-0");
    assert_eq!(kept[0]["ledgerRecorded"], true);
    assert_eq!(kept[1]["runId"], "run-4");
    assert_eq!(kept[99], new);
    let new = f.call(&["run", "explicit"]);
    let ledger = f.json(RECEIPTS);
    assert_eq!(ledger["explicit"].as_array().unwrap().len(), 100);
    assert_eq!(ledger["explicit"][0]["runId"], "run-4");
    assert_eq!(ledger["explicit"][99], new);
}

#[test]
fn history_full_of_protected_rows_refuses_admission_without_writing() {
    let f = standalone("/usr/bin/true");
    f.apply(&["install"]);
    let mut rows = seeded_history(&f, 100);
    for row in &mut rows {
        row["ledgerRecorded"] = json!(false);
    }
    for unfinished in [false, true] {
        if unfinished {
            for row in &mut rows {
                row["processOutcome"] = json!("running");
                row["finishedAt"] = Value::Null;
                row["exitCode"] = Value::Null;
            }
        }
        f.put(RECEIPTS, json!({"explicit":rows}));
        let before = f.read(RECEIPTS);
        let state = f.read(".ajob/state.json");
        f.reject(&["run", "explicit"]);
        assert_eq!(f.read(RECEIPTS), before);
        assert_eq!(f.read(".ajob/state.json"), state);
    }
}

#[test]
fn legacy_history_accepts_finished_skips_and_holds_ambiguous_rows() {
    let f = Fixture::new();
    let file = ".maru/jobs-state/sample.receipts.json";
    let mut rows = Vec::new();
    for outcome in ["exited", "skipped_active", "disabled", "deduplicated"] {
        let mut row = json!({"requestId":"req","runId":outcome,"source":"calendar","jobRevision":"old",
            "scheduledFireAt":3999999999u64,"admittedAt":3999999999u64,"finishedAt":4000000000u64,
            "verificationOutcome":"opaque","processOutcome":outcome});
        if outcome == "exited" {
            row["exitCode"] = json!(0);
            row["ledgerRecorded"] = json!(true);
        }
        rows.push(row);
    }
    f.put(file, json!(rows));
    let plan = f.call(IMPORT);
    assert_eq!(plan["selected"], json!(["sample"]));
    for steps in [json!([]), json!([{"id":"extra","outcome":"not_started"}])] {
        let mut changed = rows.clone();
        changed[0]["steps"] = steps;
        f.put(file, json!(changed));
        assert_eq!(f.call(IMPORT)["selected"], json!([]));
    }
    for outcome in [
        "running",
        "admitted",
        "interrupted",
        "failed",
        "unexpected",
        "cooling_down",
        "skipped_unchanged",
        "not_started",
    ] {
        let mut changed = rows.clone();
        changed[0]["processOutcome"] = json!(outcome);
        f.put(file, json!(changed));
        f.reject(&[
            "import",
            "maru",
            "--confirm",
            plan["fingerprint"].as_str().unwrap(),
        ]);
        assert_eq!(f.call(IMPORT)["selected"], json!([]));
    }
    let mut interruption = rows[1].clone();
    interruption["processOutcome"] = json!("interrupted");
    interruption["runId"] = json!("lost");
    let mut unresolved = rows.clone();
    unresolved.push(interruption.clone());
    f.put(file, json!(unresolved));
    assert_eq!(f.call(IMPORT)["selected"], json!([]));

    rows.insert(0, interruption);
    rows[0]["finishedAt"] = Value::Null;
    f.put(file, json!(rows));
    assert_eq!(f.call(IMPORT)["selected"], json!([]));
    rows[0]["finishedAt"] = json!(3999999998u64);
    rows[1]["ledgerRecorded"] = json!(false);
    f.put(file, json!(rows));
    assert_eq!(f.call(IMPORT)["selected"], json!([]));

    rows[1]["ledgerRecorded"] = json!(true);
    f.put(file, json!(rows));
    assert_eq!(f.apply(IMPORT)["selected"], json!(["sample"]));
    assert!(f.call(&["status"])["confirmed"]["sample"].is_string());
    assert_eq!(f.call(&["tick"]), json!([]));
    assert!(!f.root().join("counter").exists());
}
