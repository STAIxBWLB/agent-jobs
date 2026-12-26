use super::*;

fn declared(steps: &str) -> Fixture {
    let f = standalone("/bin/sh");
    f.write(
        JOBS,
        &format!(
            r#"schema = 2
[[jobs]]
id = "explicit"
title = "Pipeline"
schedule = {{hour = 0, minute = 0, recoveryMode = "missedFire", recoveryIntervalSeconds = 30}}
logs = {{dir = "logs"}}
{steps}
"#
        ),
    );
    f.put(".ajob/state.json", json!({"explicit":{}}));
    f
}

#[test]
fn preview_lists_steps_without_changing_the_scheduler_command() {
    let f = standalone("/bin/sh");
    let original = f.read(JOBS);
    for scheduler in ["launchd", "systemd"] {
        let args = ["--scheduler", scheduler, "install"];
        f.write(JOBS, &original);
        let before = f.call(&args);
        let declaration = original.replace("program = {command = \"/bin/sh\"}", "");
        f.write(
            JOBS,
            &format!(
                r#"{declaration}
[[jobs.steps]]
id = "check"
program = {{ command = "/bin/sh", args = ["-c", "{SECRET}"], env = {{ PRIVATE = "{SECRET}" }} }}
timeoutSeconds = 5
skipUnchanged = {{ paths = ["pending"] }}
cooldown = {{ exitCodes = [42], seconds = 60 }}
"#
            ),
        );
        let plan = f.call(&args);
        let step = &plan["steps"]["explicit"][0];
        assert_eq!(step["id"], "check");
        assert_eq!(step["program"]["command"], "/bin/sh");
        assert_eq!(step["program"]["environmentKeys"], json!(["PRIVATE"]));
        assert_eq!(step["onFailure"], "stop");
        assert_eq!(step["timeoutSeconds"], 5);
        assert_eq!(step["skipUnchanged"]["paths"], json!(["pending"]));
        assert_eq!(step["cooldown"]["exitCodes"], json!([42]));
        assert_eq!(step["cooldown"]["seconds"], 60);
        assert_ne!(before["fingerprint"], plan["fingerprint"]);
        for field in ["contents", "timer", "label"] {
            assert_eq!(before["units"][0][field], plan["units"][0][field]);
        }
        let edited = f.read(JOBS).replace("seconds = 60", "seconds = 61");
        f.write(JOBS, &edited);
        f.reject(&[
            "--scheduler",
            scheduler,
            "install",
            "--confirm",
            plan["fingerprint"].as_str().unwrap(),
        ]);
        assert_eq!(fs::read_dir(f.root().join(".ajob")).unwrap().count(), 2);
    }
}

#[test]
fn an_interruption_after_an_earlier_failure_holds_the_job() {
    let f = declared(
        r#"
[[jobs.steps]]
id = "a"
program = { command = "/bin/sh", args = ["-c", "exit 17"] }
onFailure = "continue"
[[jobs.steps]]
id = "b"
program = { command = "/bin/sh", args = ["-c", "kill -TERM $PPID; exec sleep 5"] }
onFailure = "continue"
[[jobs.steps]]
id = "c"
program = { command = "/usr/bin/true" }
"#,
    );
    f.apply(&["install"]);
    let out = f.command(&["exec", "explicit"]).output().unwrap();
    assert!(!out.status.success());
    let row = &f.json(".ajob/receipts.json")["explicit"][0];
    assert_eq!(row["steps"][0]["exitCode"], 17);
    assert_eq!(row["steps"][1]["outcome"], "interrupted");
    assert_eq!(row["steps"][2]["outcome"], "not_started");
    assert_eq!(row["processOutcome"], "interrupted");
    assert!(row["finishedAt"].is_null() && row["exitCode"].is_null());
}

#[test]
fn ordered_failure_policy_keeps_first_exit_and_does_not_retry_a_failed_fire() {
    for (policy, calls) in [("", "a\n"), ("onFailure = 'continue'", "a\nb\nc\n")] {
        let f = declared(&format!(
            r#"
[[jobs.steps]]
id = "a"
program = {{ command = "/bin/sh", args = ["-c", "echo a >> calls; exit 17"] }}
{policy}
[[jobs.steps]]
id = "b"
program = {{ command = "/bin/sh", args = ["-c", "echo b >> calls"] }}
[[jobs.steps]]
id = "c"
program = {{ command = "/bin/sh", args = ["-c", "echo c >> calls; exit 3"] }}
[[jobs.steps]]
id = "d"
program = {{ command = "/bin/sh", args = ["-c", "echo d >> calls"] }}
"#
        ));
        f.apply(&["install"]);
        let failed = f.command(&["exec", "explicit"]).output().unwrap();
        assert!(!failed.status.success());
        let row = output(failed);
        assert_eq!(row["processOutcome"], "exited");
        assert_eq!(row["exitCode"], 17);
        assert_eq!(row["steps"][0]["exitCode"], 17);
        assert_eq!(row["steps"][3]["outcome"], "not_started");
        if policy.is_empty() {
            assert_eq!(row["steps"][1]["outcome"], "not_started");
            assert_eq!(row["steps"][2]["outcome"], "not_started");
        } else {
            assert_eq!(row["steps"][1]["exitCode"], 0);
            assert_eq!(row["steps"][2]["exitCode"], 3);
        }
        let mut state = f.json(".ajob/state.json");
        assert!(state["explicit"]["lastSuccessAt"].is_null());
        state["explicit"]["lastRunAt"] = json!(1);
        f.put(".ajob/state.json", state);
        assert_eq!(f.call(&["tick"]), json!([]));
        outcome(&f, &["exec", "explicit"], "deduplicated");
        assert_eq!(f.call(&["status"])["steps"]["explicit"], row["steps"]);
        assert_eq!(f.read("calls"), calls);
    }
}

#[test]
fn quiet_skip_requires_a_complete_pre_execution_fingerprint_and_success() {
    let f = declared(
        r#"
[[jobs.steps]]
id = "collect"
program = { command = "/bin/sh", args = ["-c", "echo ran >> calls; if test -f fail; then exit 9; fi; if test -f edit; then echo later > input; fi"] }
skipUnchanged = { paths = ["input", "pending"] }
[[jobs.steps]]
id = "follow"
program = { command = "/bin/sh", args = ["-c", "echo next >> follow"] }
"#,
    );
    fs::create_dir_all(f.root().join("pending/nested")).unwrap();
    f.write("pending/nested/a", "one");
    f.write("input", "before");
    f.write("edit", "");
    f.apply(&["install"]);
    let run = |expected: &str, count: usize| {
        let row = f.call(&["run", "explicit"]);
        let first = &row["steps"][0];
        assert_eq!(first["outcome"], expected);
        assert_eq!(
            first["startedAt"].is_null(),
            expected == "skipped_unchanged"
        );
        assert_eq!(row["steps"][1]["exitCode"], 0);
        assert_eq!(f.read("calls"), "ran\n".repeat(count));
    };
    run("exited", 1);
    fs::remove_file(f.root().join("edit")).unwrap();
    run("exited", 2); // the step changed its own input
    run("skipped_unchanged", 2);
    f.write("pending/nested/a", "two");
    run("exited", 3); // same length, different bytes
    f.write("pending/b", "two");
    run("exited", 4);
    fs::rename(f.root().join("pending/b"), f.root().join("pending/c")).unwrap();
    run("exited", 5);
    f.write("fail", "");
    f.write("input", "different");
    f.reject(&["run", "explicit"]);
    assert_eq!(f.read("calls"), "ran\n".repeat(6));
    fs::remove_file(f.root().join("fail")).unwrap();
    run("exited", 7);
    run("skipped_unchanged", 7);
    // An unreadable descendant must not disappear from the comparison,
    // even when every readable file still matches the previous fingerprint.
    #[cfg(unix)]
    std::os::unix::fs::symlink("missing", f.root().join("pending/broken")).unwrap();
    #[cfg(not(unix))]
    fs::remove_file(f.root().join("input")).unwrap();
    run("exited", 8);
    run("exited", 9);
    assert_eq!(f.read("follow"), "next\n".repeat(10));
}

#[test]
fn identical_inputs_are_tracked_per_job_and_step_without_legacy_state() {
    let f = declared(
        r#"
[[jobs.steps]]
id = "one"
program = { command = "/bin/sh", args = ["-c", "echo one >> calls"] }
skipUnchanged = { paths = ["input"] }
[[jobs.steps]]
id = "two"
program = { command = "/bin/sh", args = ["-c", "echo two >> calls"] }
skipUnchanged = { paths = ["input"] }
"#,
    );
    f.write("input", "same");
    let mut jobs: ajob_core::Jobs = toml::from_str(&f.read(JOBS)).unwrap();
    let mut second = jobs.jobs[0].clone();
    second.id = "second".into();
    second.logs.dir = "other-logs".into();
    jobs.jobs.push(second);
    f.write(JOBS, &toml::to_string(&jobs).unwrap());
    let before = f.read(MARU);
    f.apply(&["install"]);
    for id in ["explicit", "second"] {
        let first = f.call(&["run", id]);
        assert_eq!(first["steps"][0]["exitCode"], 0);
        assert_eq!(first["steps"][1]["exitCode"], 0);
        let second = f.call(&["run", id]);
        assert_eq!(second["steps"][0]["outcome"], "skipped_unchanged");
        assert_eq!(second["steps"][1]["outcome"], "skipped_unchanged");
        assert_eq!(second["exitCode"], 0);
    }
    assert_eq!(f.read("calls"), "one\ntwo\none\ntwo\n");
    assert_eq!(before, f.read(MARU));
    assert_eq!(
        fs::read_dir(f.root().join(".maru/jobs-state"))
            .unwrap()
            .count(),
        0
    );
}

#[cfg(unix)]
#[test]
fn outbound_descendant_runs_step_without_blocking_other_jobs() {
    check_runtime_link("inbox/pending/nested/link");
}

#[cfg(unix)]
#[test]
fn replaced_input_or_ancestor_does_not_break_snapshots() {
    check_runtime_link("inbox/pending");
    check_runtime_link("inbox");
}

#[cfg(unix)]
fn check_runtime_link(replaced: &str) {
    let f = declared(
        r#"
[[jobs.steps]]
id = "collect"
program = { command = "/bin/sh", args = ["-c", "echo ran >> calls"] }
skipUnchanged = { paths = ["inbox/pending"] }

[[jobs]]
id = "other"
title = "Independent job"
program = { command = "/bin/sh", args = ["-c", "echo fired >> other"] }
schedule = { hour = 0, minute = 0, recoveryMode = "missedFire", recoveryIntervalSeconds = 30 }
logs = { dir = "other-logs" }
"#,
    );
    f.put(".ajob/state.json", json!({"explicit":{}, "other":{}}));
    fs::create_dir_all(f.root().join("inbox/pending/nested")).unwrap();
    f.write("inbox/pending/input", "unchanged");
    f.apply(&["install"]);
    let run = || f.call(&["run", "explicit"]);
    assert_eq!(run()["steps"][0]["outcome"], "exited");
    assert_eq!(run()["steps"][0]["outcome"], "skipped_unchanged");

    let outside = tempfile::tempdir().unwrap();
    if replaced == "inbox" {
        fs::create_dir(outside.path().join("pending")).unwrap();
    }
    let target = f.root().join(replaced);
    if target.exists() {
        fs::rename(&target, f.root().join("original")).unwrap();
    }
    std::os::unix::fs::symlink(outside.path(), &target).unwrap();
    let tick = f.call(&["tick"]);
    assert_eq!(tick.as_array().unwrap().len(), 1);
    assert_eq!(tick[0]["source"], "recovery");
    assert_eq!(f.read("other"), "fired\n");
    assert!(f.call(&["status"])["confirmed"]["other"].is_string());
    assert_eq!(f.call(&["install"])["selected"], json!([]));

    // Ignoring the link would match the old fingerprint. Following the link
    // would also produce a stable fingerprint on the next request.
    for _ in 0..2 {
        assert_eq!(run()["steps"][0]["outcome"], "exited");
    }
    assert_eq!(f.read("calls"), "ran\nran\nran\n");
}
