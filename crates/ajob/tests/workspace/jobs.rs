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
    assert_eq!(only(&f)["failure"]["outcome"], "interrupted");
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
    let refused = f.command(&["--live", "jobs"]).output().unwrap();
    assert_eq!(refused.status.code(), Some(2));
}
