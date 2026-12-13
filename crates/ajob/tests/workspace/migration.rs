use super::*;

#[test]
fn preview_stale_and_repeat_do_not_mutate() {
    let f = Fixture::new();
    let original = f.read(MARU);
    let s = f.read(SCHEDULER);
    let preview = f.call(IMPORT);
    assert_eq!(preview["selected"], json!(["sample"]));
    assert!(preview["excluded"]["paused"].is_string());
    assert!(preview["excluded"]["calendar-sync"].is_string());
    assert_eq!(preview["retire"].as_array().unwrap().len(), 2);
    assert_eq!(preview["environment_keys"]["sample"], json!(["TEST_TOKEN"]));
    let xml = preview["units"][0]["contents"].as_str().unwrap();
    let plist = plist::Value::from_reader_xml(xml.as_bytes()).unwrap();
    let plist = plist.as_dictionary().unwrap();
    assert_eq!(plist["StartCalendarInterval"].as_array().unwrap().len(), 2);
    assert!(!plist.contains_key("StartInterval"));
    assert!(xml.contains("<string>exec</string>"));
    assert!(
        preview["units"][1]["contents"]
            .as_str()
            .unwrap()
            .contains("<string>tick</string>")
    );
    let fingerprint = preview["fingerprint"].as_str().unwrap();
    let stale = ["import", "maru", "--confirm", fingerprint];
    f.write(MARU, &format!("{original}\n"));
    f.reject(&stale);
    assert_eq!(f.read(MARU), format!("{original}\n"));
    f.write(MARU, &original);
    f.put(STATE, json!({"lastSuccessAt":22}));
    f.reject(&stale);
    assert_eq!(f.read(SCHEDULER), s);
    assert_eq!(fs::read_dir(f.root().join(".ajob")).unwrap().count(), 1);
    let latest = f.call(IMPORT);
    assert_ne!(latest["fingerprint"], preview["fingerprint"]);
    assert!(latest["declaration_hash"].is_string());
    assert_eq!(f.apply(IMPORT)["applied"], true);
    let files = [
        MARU,
        STATE,
        JOBS,
        SCHEDULER,
        ".ajob/state.json",
        ".ajob/recovery.json",
    ];
    let snapshot = files.map(|name| f.read(name));
    f.reject(&[
        "import",
        "maru",
        "--confirm",
        latest["fingerprint"].as_str().unwrap(),
    ]);
    assert_eq!(f.apply(IMPORT)["applied"], false);
    assert_eq!(files.map(|name| f.read(name)), snapshot);
    assert_eq!(f.json(MARU)["jobs"][0]["enabled"], false);
    assert_eq!(f.json(STATE)["agentEnabled"], false);
    assert_eq!(f.apply(&["rollback"])["applied"], true);
    assert_eq!(f.read(MARU), original);
    assert_eq!(f.json(STATE), json!({"lastSuccessAt":22}));
    assert!(!f.root().join(JOBS).exists());
}

#[test]
fn conflicting_units_and_manual_queue_stay_untouched() {
    let f = Fixture::new();
    let original = f.json(SCHEDULER);
    for field in [
        "/units/0/label",
        "/units/1/label",
        "/units/1/observed/program/command",
    ] {
        let mut v = original.clone();
        *v.pointer_mut(field).unwrap() = json!("changed");
        f.put(SCHEDULER, v.clone());
        assert_eq!(f.call(IMPORT)["selected"], json!([]));
        assert_eq!(f.json(SCHEDULER), v);
    }
    f.put(SCHEDULER, original);
    fs::create_dir(f.root().join(".maru/jobs-state/sample.manual-requests")).unwrap();
    f.write(".maru/jobs-state/sample.manual-requests/request", "pending");
    assert_eq!(f.call(IMPORT)["selected"], json!([]));
}

#[test]
fn import_uses_effective_enabled_and_restores_flags_units_and_missing_files() {
    let f = Fixture::new();
    let mut manifest = f.json(MARU);
    manifest["jobs"][0]["enabled"] = json!(false);
    manifest["jobs"].as_array_mut().unwrap().push(json!({
        "id":"retired","enabled":true,"retired":true,"title":"Retired",
        "program":{"command":"/usr/bin/false"},"schedule":{"hour":1,"minute":1},"logs":{"dir":"logs"}
    }));
    f.put(MARU, manifest);
    let previous = f.read(MARU);
    let state = json!({"agentEnabled":true,"installBaselineAt":42,"lastSuccessAt":4000000000u64,"lastSuccessFireAt":3999999999u64,"wrapperExecutable":"old"});
    f.put(STATE, state.clone());
    let old = f.read(STATE);
    let mut scheduler = f.json(SCHEDULER);
    for id in ["paused", "retired"] {
        scheduler["units"]
            .as_array_mut()
            .unwrap()
            .push(json!({"owner":"maru","id":id,"label":id,
            "active":false,"disabled":true,"contents":"inactive"}));
    }
    f.put(SCHEDULER, scheduler.clone());
    let preview = f.call(IMPORT);
    assert_eq!(preview["selected"], json!(["sample"]));
    assert_eq!(preview["excluded"]["paused"], "disabled or retired");
    assert_eq!(preview["excluded"]["retired"], "disabled or retired");
    assert_eq!(f.apply(IMPORT)["applied"], true);
    let units = f.json(SCHEDULER)["units"].clone();
    let active: Vec<_> = units
        .as_array()
        .unwrap()
        .iter()
        .filter(|u| u["active"] == true)
        .collect();
    assert_eq!(active.len(), 2);
    assert!(active.iter().all(|u| u["owner"] == "ajob"));
    assert_eq!(active[0]["id"], "sample");
    assert_eq!(active[1]["id"], "guard");
    let jobs: ajob_core::Jobs = toml::from_str(&f.read(JOBS)).unwrap();
    assert_eq!(jobs.jobs.len(), 1);
    assert!(jobs.jobs[0].enabled);
    assert_eq!(f.json(STATE)["agentEnabled"], false);
    assert_eq!(f.json(STATE)["wrapperExecutable"], "old");
    for field in ["lastSuccessAt", "lastSuccessFireAt", "installBaselineAt"] {
        assert_eq!(f.json(".ajob/state.json")["sample"][field], state[field]);
    }
    assert_eq!(f.call(&["tick"]), json!([]));
    outcome(&f, &["exec", "sample"], "deduplicated");
    assert!(!f.root().join("counter").exists());
    assert_eq!(f.call(&["run", "sample"])["exitCode"], 0);
    assert_eq!(f.read("counter"), "ran\n");
    f.apply(&["rollback"]);
    assert_eq!(f.read(STATE), old);
    assert_eq!(f.read(MARU), previous);
    assert_eq!(
        serde_json::from_value::<Vec<ajob_core::Unit>>(f.json(SCHEDULER)["units"].clone()).unwrap(),
        serde_json::from_value::<Vec<ajob_core::Unit>>(scheduler["units"].clone()).unwrap()
    );
    assert!(!f.root().join(JOBS).exists());
    f.reject(&["run", "sample"]);
    assert_eq!(f.read("counter"), "ran\n");
}

#[test]
fn stopped_unreadable_or_mismatched_legacy_registrations_are_held() {
    let f = Fixture::new();
    for text in [
        r#"{"agentEnabled":false}"#,
        r#"{"agentEnabled":"true"}"#,
        "broken",
        "[]",
        "null",
    ] {
        f.write(STATE, text);
        assert_eq!(f.apply(IMPORT)["selected"], json!([]), "{text}");
        assert_eq!(f.read(STATE), text);
    }
    f.put(STATE, json!({"agentEnabled":true}));
    let original = f.json(SCHEDULER);
    for i in 0..2 {
        for (field, value) in [("disabled", true), ("active", false)] {
            let mut scheduler = original.clone();
            scheduler["units"][i][field] = json!(value);
            f.put(SCHEDULER, scheduler);
            assert_eq!(f.apply(IMPORT)["selected"], json!([]));
        }
    }
    assert!(!f.root().join(JOBS).exists());
}

#[test]
fn malformed_or_reactivated_legacy_source_does_not_block_unrelated_jobs() {
    let f = Fixture::new();
    f.write(
        JOBS,
        r#"schema = 2
[[jobs]]
id = "independent"
title = "Independent"
program = { command = "/usr/bin/true" }
schedule = { hour = 2, minute = 0, recoveryMode = "missedFire", recoveryIntervalSeconds = 60 }
logs = { dir = "logs" }
"#,
    );
    f.put(".ajob/state.json", json!({"independent":{}}));
    f.apply(&["install"]);
    f.apply(IMPORT);
    let old = f.read(MARU);
    for text in ["{bad", r#"{"schema":1,"jobs":[]}"#] {
        f.write(MARU, text);
        f.reject(IMPORT);
        f.reject(&["run", "sample"]);
        f.put(".ajob/state.json", json!({"independent":{}}));
        assert_eq!(f.call(&["tick"])[0]["exitCode"], 0);
        assert_eq!(f.call(&["run", "independent"])["exitCode"], 0);
        assert!(f.call(&["status"])["drift"]["sample"].is_string());
    }
    f.write(MARU, &old);
    let mut manifest = f.json(MARU);
    manifest["jobs"][0]["enabled"] = json!(true);
    f.put(MARU, manifest);
    f.reject(&["run", "sample"]);
    f.write(MARU, &old);
    f.put(STATE, json!({"agentEnabled":true}));
    f.reject(&["exec", "sample"]);
    f.reject(&["rollback"]);
    assert!(!f.root().join("counter").exists());
}

#[test]
fn busy_legacy_lock_stops_confirmation_and_preview_creates_no_locks() {
    let f = Fixture::new();
    f.put(STATE, json!({"lastSuccessAt":22}));
    let preview = f.call(IMPORT);
    assert_eq!(preview["selected"], json!(["sample"]));
    assert!(
        f.lock_files().is_empty(),
        "preview must create no lock files"
    );
    let fingerprint = preview["fingerprint"].as_str().unwrap();
    let confirm = ["import", "maru", "--confirm", fingerprint];
    for kind in ["receipts", "state", "run", "manual-requests"] {
        let lock = format!("sample.{kind}");
        let before = f.durable();
        let holder = f.hold(&[&lock]);
        let locks = f.lock_files();
        let out = f.command(&confirm).output().unwrap();
        assert!(!out.status.success());
        check_redaction(&out);
        let reason = String::from_utf8_lossy(&out.stderr);
        assert!(reason.contains(kind) && reason.contains("busy") && reason.contains("Retry"));
        assert_eq!(f.durable(), before, "{kind} lock held");
        assert_eq!(f.lock_files(), locks);
        drop(holder);
    }
    // The same confirmation succeeds once the legacy writer releases.
    assert_eq!(f.call(&confirm)["applied"], true);
}

#[test]
fn first_import_creates_missing_legacy_lock_directory_only_after_confirmation() {
    let f = Fixture::new();
    let dir = f.root().join(".maru/jobs-state");
    fs::remove_dir(&dir).unwrap();
    let preview = f.call(IMPORT);
    f.reject(&["import", "maru", "--confirm", "stale"]);
    assert!(!dir.exists());
    let fingerprint = preview["fingerprint"].as_str().unwrap();
    assert_eq!(
        f.call(&["import", "maru", "--confirm", fingerprint])["applied"],
        true
    );
    assert_eq!(f.lock_files().len(), 4);
    assert_eq!(f.apply(&["rollback"])["applied"], true);
    assert!(!f.root().join(STATE).exists());
}

#[test]
fn completion_or_request_after_preview_is_never_lost() {
    // Get the current fire from an isolated copy of the same schedule.
    let reference = external();
    reference.apply(&["install"]);
    let success = reference.call(&["run", "sample"]);
    let fire = success["scheduledFireAt"].as_u64().unwrap();
    let done = success["finishedAt"].as_u64().unwrap();
    let f = Fixture::new();
    let preview = f.call(IMPORT);
    let confirm = [
        "import",
        "maru",
        "--confirm",
        preview["fingerprint"].as_str().unwrap(),
    ];
    // The legacy writer finishes the current fire while holding its locks,
    // between our preview and confirmation.
    let holder = f.hold(&["sample.run", "sample.state", "sample.receipts"]);
    f.reject(&confirm);
    f.put(
        STATE,
        json!({"lastSuccessAt":done,"lastSuccessFireAt":fire,"lastExitCode":0}),
    );
    drop(holder);
    let before = f.durable();
    f.reject(&confirm);
    assert_eq!(f.durable(), before);
    assert_eq!(f.json(STATE)["lastSuccessAt"], done);
    // A fresh import carries the completion, so the same fire stays done.
    assert_eq!(f.apply(IMPORT)["applied"], true);
    let state = &f.json(".ajob/state.json")["sample"];
    assert_eq!(state["lastSuccessAt"], done);
    assert_eq!(state["lastSuccessFireAt"], fire);
    assert_eq!(f.call(&["tick"]), json!([]));
    assert!(!f.root().join("counter").exists());

    // A manual request arriving after preview also stops the stale attempt.
    f.apply(&["rollback"]);
    let preview = f.call(IMPORT);
    let holder = f.hold(&["sample.manual-requests", "sample.state"]);
    fs::create_dir(f.root().join(".maru/jobs-state/sample.manual-requests")).unwrap();
    f.write(".maru/jobs-state/sample.manual-requests/request", "pending");
    drop(holder);
    f.reject(&[
        "import",
        "maru",
        "--confirm",
        preview["fingerprint"].as_str().unwrap(),
    ]);
    assert_eq!(
        f.read(".maru/jobs-state/sample.manual-requests/request"),
        "pending"
    );
    assert_eq!(f.call(IMPORT)["selected"], json!([]));
}
