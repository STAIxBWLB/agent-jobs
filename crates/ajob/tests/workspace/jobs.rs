//! The list for other programs: which jobs it holds and when a failure leaves it.
use super::*;

/// A job that succeeds while `ok` exists in the workspace.
fn switchable() -> Fixture {
    let f = standalone("/bin/sh");
    let jobs = f.read(JOBS).replace(
        r#"{command = "/bin/sh"}"#,
        r#"{command = "/bin/sh", args = ["-c", "test -e ok"]}"#,
    );
    f.write(JOBS, &jobs);
    f
}

/// The only job listed, after checking that the reader changes nothing.
fn only(f: &Fixture) -> Value {
    let before = f.durable();
    let list = f.call(&["jobs"]);
    assert_eq!(f.durable(), before);
    assert_eq!(list["api"], 1);
    assert_eq!(list["mode"], "simulated");
    let jobs = list["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 1);
    jobs[0].clone()
}

fn fail(f: &Fixture, command: &str) {
    let out = f.command(&[command, "explicit"]).output().unwrap();
    assert!(!out.status.success());
}

#[test]
fn a_failure_stays_until_a_scheduled_or_manual_run_succeeds() {
    let f = switchable();
    // Declared only.
    let job = only(&f);
    assert_eq!(job["inventory"], "unregistered");
    assert_eq!(job["failure"], Value::Null);
    f.apply(&["install"]);
    let job = only(&f);
    assert_eq!(job["inventory"], "aligned");
    assert_eq!(job["outcome"], "unknown");
    assert_eq!(job["verification"], "unknown");
    assert!(job["nextAt"].as_u64() > job["dueAt"].as_u64());
    assert_eq!(job["failure"], Value::Null);

    fail(&f, "exec");
    let job = only(&f);
    assert_eq!(job["verification"], "failed");
    let row = f.json(RECEIPTS)["explicit"][0].clone();
    assert_eq!(
        job["failure"],
        json!({"outcome":"exited", "exitCode":1, "finishedAt":row["finishedAt"]})
    );

    // A manual success clears it, though the due fire stays failed.
    f.write("ok", "");
    f.call(&["run", "explicit"]);
    let job = only(&f);
    assert_eq!(job["verification"], "failed");
    assert_eq!(job["failure"], Value::Null);

    fs::remove_file(f.root().join("ok")).unwrap();
    fail(&f, "run");
    assert_eq!(only(&f)["failure"]["exitCode"], 1);

    // So does a scheduled success. The failed row now belongs to an older fire.
    let mut rows = f.json(RECEIPTS);
    for row in rows["explicit"].as_array_mut().unwrap() {
        row["scheduledFireAt"] = json!(row["scheduledFireAt"].as_u64().unwrap() - 86400);
    }
    f.put(RECEIPTS, rows);
    f.write("ok", "");
    f.call(&["exec", "explicit"]);
    let job = only(&f);
    assert_eq!(job["verification"], "verified");
    assert_eq!(job["failure"], Value::Null);
}

#[test]
fn the_order_of_the_receipts_decides_when_the_clock_steps_back() {
    let f = switchable();
    f.apply(&["install"]);
    f.write("ok", "");
    f.call(&["run", "explicit"]);
    fs::remove_file(f.root().join("ok")).unwrap();
    fail(&f, "run");
    let mut rows = f.json(RECEIPTS);
    let row = &mut rows["explicit"][1];
    for key in ["admittedAt", "startedAt", "finishedAt"] {
        row[key] = json!(row[key].as_u64().unwrap() - 600);
    }
    f.put(RECEIPTS, rows);
    assert_eq!(only(&f)["failure"]["outcome"], "exited");
}

#[test]
fn an_interrupted_run_is_a_failure_and_a_skipped_request_is_none() {
    let f = switchable();
    f.apply(&["install"]);
    fail(&f, "run");
    let mut rows = f.json(RECEIPTS);
    let mut row = rows["explicit"][0].clone();
    row["processOutcome"] = json!("skipped_active");
    row["exitCode"] = Value::Null;
    rows["explicit"].as_array_mut().unwrap().push(row.clone());
    f.put(RECEIPTS, rows.clone());
    assert_eq!(only(&f)["failure"]["outcome"], "exited");
    row["processOutcome"] = json!("interrupted");
    rows["explicit"].as_array_mut().unwrap().push(row);
    f.put(RECEIPTS, rows);
    let failure = only(&f)["failure"].clone();
    assert_eq!(failure["outcome"], "interrupted");

    // A later request for the interrupted fire is held. It is no new failure.
    let mut held = rows_of(&f).pop().unwrap();
    held["coalescedInto"] = held["runId"].clone();
    held["finishedAt"] = json!(held["finishedAt"].as_u64().unwrap() + 60);
    push(&f, held.clone());
    assert_eq!(only(&f)["failure"], failure);
    f.write("ok", "");
    f.call(&["run", "explicit"]);
    assert_eq!(only(&f)["failure"], Value::Null);
    push(&f, held);
    assert_eq!(only(&f)["failure"], Value::Null);
}

#[test]
fn an_attempt_that_launched_nothing_is_no_failure() {
    let f = switchable();
    f.apply(&["install"]);
    fail(&f, "run");
    let exited = only(&f)["failure"].clone();
    assert_eq!(exited["exitCode"], 1);
    let prior = f.json(RECEIPTS);

    // As a missing `dot` or program leaves it, then as an active cooldown does.
    let mut failed = rows_of(&f).pop().unwrap();
    failed["finishedAt"] = json!(failed["finishedAt"].as_u64().unwrap() + 60);
    failed["exitCode"] = Value::Null;
    failed["child"] = Value::Null;
    let mut cooling = failed.clone();
    failed["processOutcome"] = json!("failed");
    failed["startedAt"] = Value::Null;
    cooling["processOutcome"] = json!("cooling_down");
    cooling["steps"] = json!([{"id":"one", "outcome":"cooling_down", "exitCode":null, "startedAt":null, "finishedAt":null}]);
    for row in [failed, cooling] {
        f.put(RECEIPTS, prior.clone());
        push(&f, row.clone());
        assert_eq!(only(&f)["failure"], exited);
        f.put(RECEIPTS, json!({"explicit":[row]}));
        assert_eq!(only(&f)["failure"], Value::Null);

        // A full history of them does not evict the failure.
        let mut rows = prior["explicit"].as_array().unwrap().clone();
        let id = rows.last().unwrap()["runId"].clone();
        rows.extend((0..100).map(|i| {
            let mut row = row.clone();
            row["runId"] = json!(format!("run-{i}"));
            row["requestId"] = json!(format!("request-{i}"));
            row
        }));
        f.put(RECEIPTS, json!({"explicit":rows}));
        assert_eq!(only(&f)["failure"], exited);
        fail(&f, "run");
        let kept = rows_of(&f);
        assert_eq!(kept.len(), 100);
        assert_eq!(kept[0]["runId"], id);
        assert_ne!(kept[1]["runId"], "run-0");
    }
}

/// A Maru job that succeeds while `ok` exists in the workspace.
fn imported() -> Fixture {
    let f = Fixture::new();
    let mut manifest = f.json(MARU);
    manifest["jobs"][0]["program"]["args"] = json!(["-c", "test -e ok || exit 23"]);
    f.put(MARU, manifest.clone());
    let mut scheduler = f.json(SCHEDULER);
    for unit in scheduler["units"].as_array_mut().unwrap() {
        unit["observed"] = manifest["jobs"][0].clone();
    }
    f.put(SCHEDULER, scheduler);
    f.apply(IMPORT);
    f
}

/// An interrupted run changes no state, so a rollback leaves only its receipt.
#[test]
fn a_maru_success_clears_a_failure_that_has_no_state() {
    let f = imported();
    let state = fs::read_to_string(f.root().join(".ajob/state.json")).unwrap();
    let run = output(f.command(&["run", "sample"]).output().unwrap());
    let ended = run["finishedAt"].as_u64().unwrap();
    let mut rows = f.json(RECEIPTS);
    rows["sample"][0]["processOutcome"] = json!("interrupted");
    rows["sample"][0]["exitCode"] = Value::Null;
    rows["sample"][0]["ledgerRecorded"] = json!(false);
    f.put(RECEIPTS, rows);
    f.write(".ajob/state.json", &state);
    for (success, outcome) in [(ended - 1, json!("interrupted")), (ended, Value::Null)] {
        f.apply(&["rollback"]);
        assert!(!f.root().join(".ajob/state.json").exists());
        f.put(
            STATE,
            json!({
                "lastRunAt": success,
                "lastSuccessAt": success,
                "lastSuccessFireAt": run["scheduledFireAt"],
                "lastExitCode": 0,
            }),
        );
        f.apply(IMPORT);
        assert_eq!(only(&f)["failure"]["outcome"], outcome);
    }
}

#[test]
fn a_newer_maru_success_from_an_import_clears_a_failure() {
    let f = imported();
    f.write("ok", "");
    f.call(&["run", "sample"]);
    fs::remove_file(f.root().join("ok")).unwrap();
    let run = output(f.command(&["run", "sample"]).output().unwrap());
    let ended = run["finishedAt"].as_u64().unwrap();
    assert_eq!(only(&f)["failure"]["exitCode"], 23);

    // A success from before the failure does not clear it. A later one does,
    // even when it covers an earlier fire than our own success: runners in
    // different time zones give one schedule different fires.
    let fire = run["scheduledFireAt"].as_u64().unwrap();
    for (success, covered, code) in [
        (ended - 1, fire, json!(23)),
        (ended + 600, fire - 9 * 3600, Value::Null),
    ] {
        f.apply(&["rollback"]);
        f.put(
            STATE,
            json!({"lastSuccessAt":success, "lastSuccessFireAt":covered}),
        );
        f.apply(IMPORT);
        assert_eq!(only(&f)["failure"]["exitCode"], code);
        assert_eq!(
            f.json(".ajob/state.json")["sample"]["lastSuccessFireAt"],
            fire
        );
    }
    // The next failure counts again, although the success has a later time.
    let run = output(f.command(&["run", "sample"]).output().unwrap());
    assert!(run["finishedAt"].as_u64().unwrap() < ended + 600);
    assert_eq!(only(&f)["failure"]["finishedAt"], run["finishedAt"]);
}

/// Maru can have its receipt of a success without a state that names it.
#[test]
fn a_maru_success_that_only_a_receipt_proves_clears_a_failure() {
    for (later, code) in [(false, json!(23)), (true, Value::Null)] {
        let f = imported();
        let run = output(f.command(&["run", "sample"]).output().unwrap());
        let ended = run["finishedAt"].as_u64().unwrap();
        let success = if later { ended + 600 } else { ended - 1 };
        f.apply(&["rollback"]);
        assert!(!f.root().join(STATE).exists());
        f.put(
            ".maru/jobs-state/sample.receipts.json",
            json!([{"requestId":"req","runId":"maru","source":"calendar","jobRevision":"old",
                "scheduledFireAt":run["scheduledFireAt"],"admittedAt":success,
                "finishedAt":success,"verificationOutcome":"opaque",
                "processOutcome":"exited","exitCode":0,"ledgerRecorded":true}]),
        );
        f.apply(IMPORT);
        assert_eq!(only(&f)["failure"]["exitCode"], code);
    }
}

/// A rollback hands our own success over, so it is no news when it returns.
#[test]
fn an_own_success_from_an_import_clears_no_later_failure() {
    let f = imported();
    f.write("ok", "");
    f.call(&["run", "sample"]);
    fs::remove_file(f.root().join("ok")).unwrap();
    let run = output(f.command(&["run", "sample"]).output().unwrap());
    f.apply(&["rollback"]);
    // The clock stepped back between the two runs.
    let later = run["finishedAt"].as_u64().unwrap() + 600;
    let mut rows = f.json(RECEIPTS);
    rows["sample"][0]["finishedAt"] = json!(later);
    f.put(RECEIPTS, rows);
    let mut state = f.json(STATE);
    state["lastSuccessAt"] = json!(later);
    f.put(STATE, state);
    f.apply(IMPORT);
    assert_eq!(only(&f)["failure"]["exitCode"], 23);
}

fn rows_of(f: &Fixture) -> Vec<Value> {
    f.json(RECEIPTS)["explicit"].as_array().unwrap().clone()
}

fn push(f: &Fixture, row: Value) {
    let mut rows = f.json(RECEIPTS);
    rows["explicit"].as_array_mut().unwrap().push(row);
    f.put(RECEIPTS, rows);
}

#[test]
fn declarations_are_listed_before_there_is_an_inventory() {
    let f = switchable();
    fs::remove_file(f.root().join(SCHEDULER)).unwrap();
    let before = f.durable();
    let list = f.call(&["jobs"]);
    assert_eq!(f.durable(), before);
    assert_eq!(list["mode"], Value::Null);
    assert_eq!(list["jobs"].as_array().unwrap().len(), 1);
    let job = &list["jobs"][0];
    assert_eq!(job["id"], "explicit");
    assert_eq!(job["inventory"], "unregistered");
    assert_eq!(job["failure"], Value::Null);
    assert!(job["nextAt"].as_u64() > job["dueAt"].as_u64());

    // An external declaration is valid there, and hides no other job.
    let jobs = f.read(JOBS);
    f.write(
        JOBS,
        &format!("{jobs}externalLabel = 'org.example.legacy'\n"),
    );
    assert_eq!(f.call(&["jobs"])["jobs"][0]["inventory"], "unregistered");
    f.write(JOBS, &jobs);

    // An inventory that a change once wrote is lost, and a damaged one stays an error.
    let refused = |f: &Fixture| f.command(&["jobs"]).output().unwrap().status.code();
    f.write(SCHEDULER, "{");
    assert_eq!(refused(&f), Some(1));
    f.put(SCHEDULER, json!({"units":[]}));
    f.apply(&["install"]);
    fs::remove_file(f.root().join(SCHEDULER)).unwrap();
    assert_eq!(refused(&f), Some(1));
}

#[test]
fn a_simulated_inventory_says_which_scheduler_it_is_for() {
    for (scheduler, other) in [("launchd", "systemd"), ("systemd", "launchd")] {
        let f = switchable();
        f.apply(&["--scheduler", scheduler, "install"]);
        assert_eq!(only(&f)["inventory"], "aligned");
        let list = f.call(&["--scheduler", other, "jobs"]);
        assert_eq!(list["jobs"][0]["inventory"], "aligned");
    }
}

#[test]
fn only_jobs_that_ajob_has_are_listed() {
    // Declared and registered by Maru, awaiting import.
    let f = Fixture::new();
    assert_eq!(f.call(&["jobs"])["jobs"], json!([]));

    // After rollback the failure is nobody's.
    let f = switchable();
    f.apply(&["install"]);
    fail(&f, "run");
    f.apply(&["rollback"]);
    let job = only(&f);
    assert_eq!(job["inventory"], "unregistered");
    assert_eq!(job["failure"], Value::Null);

    // No ajob state at all.
    let empty = tempfile::tempdir().unwrap();
    let list = |root: &Path| {
        let mut command = Command::new(AJOB);
        command.arg("--workspace").arg(root).arg("jobs");
        command.output().unwrap()
    };
    let out = list(empty.path());
    assert!(out.status.success());
    assert_eq!(output(out), json!({"api":1, "mode":null, "jobs":[]}));
    assert_eq!(fs::read_dir(&empty).unwrap().count(), 0);
    assert_eq!(list(&empty.path().join("gone")).status.code(), Some(1));
}

#[test]
fn the_list_has_fixed_words_only_and_reads_the_mode_itself() {
    let f = switchable();
    f.write(
        JOBS,
        &f.read(JOBS).replace("Explicit schedule", SECRET).replace(
            "command =",
            &format!("env = {{ TOKEN = \"{SECRET}\" }}, command ="),
        ),
    );
    f.apply(&["install"]);
    fail(&f, "run");
    // `call` also checks for the secret in the title and the environment.
    let text = f.call(&["jobs"]).to_string();
    let root = f.root().canonicalize().unwrap();
    for hidden in [root.to_str().unwrap(), "/bin/sh", "test -e"] {
        assert!(!text.contains(hidden), "{hidden}");
    }
    // An invalid declaration is not quoted.
    f.write(
        JOBS,
        &f.read(JOBS)
            .replace("explicit", &format!("bad id {SECRET}")),
    );
    let invalid = f.command(&["jobs"]).output().unwrap();
    assert_eq!(invalid.status.code(), Some(1));
    let error = String::from_utf8(invalid.stderr).unwrap();
    assert!(error.contains("Cannot read this workspace"), "{error}");
    assert!(!error.contains(SECRET), "{error}");
    let refused = f.command(&["--live", "jobs"]).output().unwrap();
    assert_eq!(refused.status.code(), Some(2));
}
