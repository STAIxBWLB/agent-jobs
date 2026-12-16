use super::*;

#[test]
fn racing_manual_and_scheduled_requests_spawn_one_child() {
    let f = external();
    f.put(".ajob/state.json", json!({"sample":{}}));
    f.apply(&["install"]);
    let manual = f.command(&["run", "sample"]).spawn().unwrap();
    let calendar = f.command(&["exec", "sample"]).spawn().unwrap();
    let results = [
        manual.wait_with_output().unwrap(),
        calendar.wait_with_output().unwrap(),
    ];
    for out in &results {
        check_redaction(out);
    }
    assert_eq!(results.iter().filter(|r| r.status.success()).count(), 1);
    assert_eq!(f.read("counter"), "ran\n");
    let ledger = f.json(RECEIPTS);
    assert_eq!(ledger["sample"].as_array().unwrap().len(), 2);
    let row = &ledger["sample"][0];
    assert_eq!(row["processOutcome"], "exited");
    let skip = &ledger["sample"][1];
    assert_eq!(skip["processOutcome"], "skipped_active");
    assert_eq!(skip["coalescedInto"], row["runId"]);
    assert!(skip["child"].is_null());
    for field in ["owner", "child"] {
        assert!(row[field]["start"].is_string());
        assert!(row[field]["pid"].is_number());
    }
    assert!(row["admittedAt"].as_u64().unwrap() <= row["startedAt"].as_u64().unwrap());
    assert!(row["startedAt"].as_u64().unwrap() <= row["finishedAt"].as_u64().unwrap());
}

#[test]
fn admission_does_not_wait_for_a_child_or_publish_an_early_success() {
    const TEST_NAME: &str =
        "admission::admission_does_not_wait_for_a_child_or_publish_an_early_success";
    // Run this test in the child to probe the lock during the parent wait.
    if std::env::var_os("AJOB_TEST_LOCK_PROBE").is_some() {
        let lock = fs::File::open(".").unwrap();
        // Running publication can briefly reacquire the lock. Bound the wait
        // so a regression holding it over child.wait() fails without hanging.
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            lock.lock().unwrap();
            sender.send(lock).unwrap();
        });
        let _guard = receiver
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        let rows: Value = serde_json::from_str(&fs::read_to_string(RECEIPTS).unwrap()).unwrap();
        assert!(matches!(
            rows["explicit"][0]["processOutcome"].as_str(),
            Some("admitted" | "running")
        ));
        let states: Value =
            serde_json::from_str(&fs::read_to_string(".ajob/state.json").unwrap()).unwrap();
        assert!(states["explicit"]["lastSuccessAt"].is_null());
        fs::write("observed", "yes").unwrap();
        return;
    }
    let f = standalone(std::env::current_exe().unwrap().to_str().unwrap());
    let mut jobs: ajob_core::Jobs = toml::from_str(&f.read(JOBS)).unwrap();
    jobs.jobs[0].program.as_mut().unwrap().args = vec![
        "--exact".into(),
        TEST_NAME.into(),
        "--test-threads=1".into(),
    ];
    jobs.jobs[0]
        .program
        .as_mut()
        .unwrap()
        .env
        .insert("AJOB_TEST_LOCK_PROBE".into(), "yes".into());
    f.write(JOBS, &toml::to_string(&jobs).unwrap());
    f.apply(&["install"]);
    f.call(&["run", "explicit"]);
    assert_eq!(f.read("observed"), "yes");
}

#[test]
fn disabled_receipts_do_not_overwrite_the_last_success() {
    let f = standalone("/usr/bin/true");
    f.apply(&["install"]);
    f.call(&["run", "explicit"]);
    let before = f.read(".ajob/state.json");
    f.write(
        JOBS,
        &f.read(JOBS)
            .replace("[[jobs]]", "[[jobs]]\nenabled = false"),
    );
    outcome(&f, &["run", "explicit"], "disabled");
    outcome(&f, &["exec", "explicit"], "disabled");
    assert_eq!(f.read(".ajob/state.json"), before);
}
