use super::*;

#[test]
fn rollback_at_every_publication_boundary() {
    let f = external();
    let original = f.read(MARU);
    let units = f.json(SCHEDULER)["units"].clone();
    f.put(
        STATE,
        json!({"installBaselineAt":123,"lastSuccessFireAt":100,"lastSuccessAt":120}),
    );
    let old_state = f.read(STATE);
    f.apply(&["install"]);
    let journal = ".ajob/recovery.json";
    let mut history = f.json(journal);
    history[0]["applied"] = json!(false);
    let change = &history[0];
    let after = &change["after"];
    // Recreate each durable prefix of the external schedule install, including after activation
    // and before the applied marker. Rollback must itself be repeatable.
    for step in 0..=3 {
        f.put(journal, history.clone());
        if step >= 1 {
            f.write(SCHEDULER, change["retired"].as_str().unwrap());
        }
        if step >= 2 {
            f.write(
                ".ajob/state.json",
                change["initial_state"].as_str().unwrap(),
            );
        }
        if step >= 3 {
            f.write(SCHEDULER, after.as_str().unwrap());
        }
        let main_count = f.json(SCHEDULER)["units"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|u| u["guard"] != true)
            .count();
        assert!(main_count <= 1);
        f.reject(&["exec", "sample"]);
        assert_eq!(f.apply(&["rollback"])["applied"], true);
        assert_eq!(f.read(MARU), original);
        assert_eq!(f.read(STATE), old_state);
        assert_eq!(
            serde_json::from_value::<Vec<ajob_core::Unit>>(f.json(SCHEDULER)["units"].clone())
                .unwrap(),
            serde_json::from_value::<Vec<ajob_core::Unit>>(units.clone()).unwrap()
        );
        assert!(f.root().join(JOBS).exists());
        assert_eq!(f.apply(&["rollback"])["applied"], false);
    }
}

#[test]
fn failed_activation_restores_the_exact_previous_units() {
    let f = external();
    let mut scheduler = f.json(SCHEDULER);
    scheduler["failActivation"] = json!("sample");
    f.put(SCHEDULER, scheduler);
    let original = f.read(MARU);
    let preview = f.call(&["install"]);
    f.reject(&[
        "install",
        "--confirm",
        preview["fingerprint"].as_str().unwrap(),
    ]);
    assert_eq!(f.read(MARU), original);
    assert!(f.root().join(JOBS).exists());
    assert!(!f.root().join(STATE).exists());
    assert_eq!(f.json(SCHEDULER)["units"].as_array().unwrap().len(), 2);
    assert_eq!(f.apply(&["rollback"])["applied"], false);
}

#[test]
fn import_failure_restores_missing_state_and_old_declarations() {
    let f = Fixture::new();
    let old = f.read(MARU);
    let mut scheduler = f.json(SCHEDULER);
    scheduler["failActivation"] = json!("sample");
    f.put(SCHEDULER, scheduler.clone());
    let preview = f.call(IMPORT);
    assert_eq!(preview["selected"], json!(["sample"]));
    f.reject(&[
        "import",
        "maru",
        "--confirm",
        preview["fingerprint"].as_str().unwrap(),
    ]);
    assert_eq!(f.read(MARU), old);
    assert!(!f.root().join(STATE).exists());
    assert!(!f.root().join(JOBS).exists());
    assert!(!f.root().join(".ajob/state.json").exists());
    assert_eq!(
        f.json(SCHEDULER)["units"][0]["label"],
        scheduler["units"][0]["label"]
    );
    assert_eq!(
        f.json(SCHEDULER)["units"][1]["label"],
        scheduler["units"][1]["label"]
    );
    assert_eq!(f.apply(&["rollback"])["applied"], false);
}

#[test]
fn reimport_does_not_repeat_a_fire_completed_before_rollback() {
    let f = Fixture::new();
    f.apply(IMPORT);
    let first = f.call(&["tick"]);
    assert_eq!(first[0]["exitCode"], 0);
    let mut success = f.json(".ajob/state.json")["sample"].clone();
    // Only a run after the import sets this.
    success
        .as_object_mut()
        .unwrap()
        .remove("decidedSinceImport");
    f.apply(&["rollback"]);
    // The missing legacy state now records only the completed fire.
    assert_eq!(
        f.json(STATE),
        json!({"lastSuccessAt":success["lastSuccessAt"],"lastSuccessFireAt":success["lastSuccessFireAt"]})
    );
    f.apply(IMPORT);
    assert_eq!(f.call(&["tick"]), json!([]));
    assert_eq!(f.read("counter"), "ran\n");
    assert_eq!(f.json(".ajob/state.json")["sample"], success);

    // A later Maru fire must also win over older local evidence.
    f.apply(&["rollback"]);
    f.put(
        STATE,
        json!({"lastSuccessAt":4000000000u64, "lastSuccessFireAt":3999999999u64}),
    );
    f.apply(IMPORT);
    let merged = f.json(".ajob/state.json")["sample"].clone();
    assert_eq!(merged["lastSuccessAt"], 4000000000u64);
    assert_eq!(merged["lastSuccessFireAt"], 3999999999u64);
    assert_eq!(f.call(&["tick"]), json!([]));
    assert_eq!(f.read("counter"), "ran\n");
}

#[test]
fn rollback_after_interruption_and_failed_retry_keeps_replay_protection() {
    let f = Fixture::new();
    let mut manifest = f.json(MARU);
    manifest["jobs"][0]["program"]["args"] =
        json!(["-c", "echo ran >> counter; sleep 0.2; exit 23"]);
    f.put(MARU, manifest.clone());
    let mut scheduler = f.json(SCHEDULER);
    for unit in scheduler["units"].as_array_mut().unwrap() {
        unit["observed"] = manifest["jobs"][0].clone();
    }
    f.put(SCHEDULER, scheduler.clone());
    f.apply(IMPORT);

    // Simulate the launcher disappearing before it published the exit.
    let mut lost = output(f.command(&["exec", "sample"]).output().unwrap());
    assert_eq!(lost["exitCode"], 23);
    lost["processOutcome"] = json!("running");
    lost["finishedAt"] = Value::Null;
    lost["exitCode"] = Value::Null;
    lost["ledgerRecorded"] = json!(false);
    f.put(RECEIPTS, json!({"sample":[lost]}));
    f.put(".ajob/state.json", json!({"sample":{}}));
    let retry = output(f.command(&["run", "sample"]).output().unwrap());
    assert_eq!(retry["exitCode"], 23);
    let history = f.json(RECEIPTS);
    let prior = &history["sample"][0];
    assert_eq!(prior["processOutcome"], "interrupted");
    assert!(prior["finishedAt"].is_number());
    assert_eq!(prior["ledgerRecorded"], false);
    f.reject(&["doctor"]);

    assert_eq!(f.apply(&["rollback"])["applied"], true);
    assert_eq!(f.json(MARU), manifest);
    assert!(!f.root().join(JOBS).exists());
    assert_eq!(
        serde_json::from_value::<Vec<ajob_core::Unit>>(f.json(SCHEDULER)["units"].clone()).unwrap(),
        serde_json::from_value::<Vec<ajob_core::Unit>>(scheduler["units"].clone()).unwrap()
    );
    assert_eq!(f.json(RECEIPTS), history);
    assert_eq!(f.apply(IMPORT)["applied"], true);
    let denied = outcome(&f, &["exec", "sample"], "interrupted");
    assert_eq!(denied["coalescedInto"], prior["runId"]);
    assert_eq!(f.read("counter"), "ran\nran\n");
}

#[test]
fn rollback_reports_legacy_evidence_holds_without_changing_ownership() {
    let f = Fixture::new();
    f.apply(IMPORT);
    let preview = f.call(&["rollback"]);
    let fingerprint = preview["fingerprint"].as_str().unwrap();
    let ownership =
        || [MARU, STATE, JOBS, SCHEDULER, ".ajob/recovery.json"].map(|file| f.read(file));
    let before = ownership();
    fs::create_dir(f.root().join(".maru/jobs-state/sample.manual-requests")).unwrap();
    for (file, reason) in [
        (
            ".maru/jobs-state/sample.manual-requests/request",
            "queued manual requests",
        ),
        (
            ".maru/jobs-state/sample.receipts.json",
            "unreadable legacy receipts",
        ),
    ] {
        f.write(file, SECRET);
        for args in [&["rollback"][..], &["rollback", "--confirm", fingerprint]] {
            let out = f.command(args).output().unwrap();
            assert!(!out.status.success());
            check_redaction(&out);
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(
                error.contains("sample") && error.contains(reason),
                "{error}"
            );
            assert!(!error.contains("declarations changed"));
        }
        assert_eq!(f.read(file), SECRET);
        assert_eq!(ownership(), before);
        fs::remove_file(f.root().join(file)).unwrap();
    }
    assert_eq!(f.apply(&["rollback"])["applied"], true);
}

#[test]
fn busy_legacy_lock_stops_rollback_without_changes() {
    let f = Fixture::new();
    f.apply(IMPORT);
    let preview = f.call(&["rollback"]);
    let confirm = [
        "rollback",
        "--confirm",
        preview["fingerprint"].as_str().unwrap(),
    ];
    for kind in ["run", "state", "receipts", "manual-requests"] {
        let lock = format!("sample.{kind}");
        let before = f.durable();
        let holder = f.hold(&[&lock]);
        f.reject(&confirm);
        assert_eq!(f.durable(), before, "{kind} lock held");
        drop(holder);
    }
    assert_eq!(f.call(&confirm)["applied"], true);
}

#[test]
fn two_jobs_in_either_lock_order_never_leave_partial_ownership() {
    let f = two_jobs();
    let preview = f.call(IMPORT);
    assert_eq!(preview["selected"], json!(["other", "sample"]));
    let confirm = [
        "import",
        "maru",
        "--confirm",
        preview["fingerprint"].as_str().unwrap(),
    ];
    let before = f.durable();
    // The writer acquires locks in either order, including opposite to the plan.
    for locks in [["other.state", "sample.run"], ["sample.run", "other.state"]] {
        let holder = f.hold(&locks);
        f.reject(&confirm);
        assert_eq!(f.durable(), before, "{locks:?} held");
        drop(holder);
    }
    // Contention on the final job must release the first job's locks too.
    let holder = f.hold(&["sample.receipts"]);
    f.reject(&confirm);
    assert_eq!(f.durable(), before);
    drop(holder);
    drop(f.hold(&["sample.run", "sample.state", "other.run", "other.state"]));
    // Injected activation failure still restores both jobs under the locks.
    let mut scheduler = f.json(SCHEDULER);
    scheduler["failActivation"] = json!("other");
    f.put(SCHEDULER, scheduler);
    let before = f.durable();
    let preview = f.call(IMPORT);
    f.reject(&[
        "import",
        "maru",
        "--confirm",
        preview["fingerprint"].as_str().unwrap(),
    ]);
    // Recovery rewrites the scheduler and an empty journal in canonical form.
    let units = |text: &Option<String>| {
        let v: Value = serde_json::from_str(text.as_deref().unwrap()).unwrap();
        serde_json::from_value::<Vec<ajob_core::Unit>>(v["units"].clone()).unwrap()
    };
    let after = f.durable();
    assert_eq!(after.len(), before.len());
    for ((name, now), (_, was)) in after.iter().zip(&before) {
        match name.as_str() {
            SCHEDULER => assert_eq!(units(now), units(was)),
            ".ajob/recovery.json" => assert_eq!(now.as_deref(), Some("[]")),
            _ => assert_eq!(now, was, "{name}"),
        }
    }
    assert_eq!(f.apply(&["rollback"])["applied"], false);
}

/// Independent copy of the legacy runner's `last_success_covers_fire` rule.
fn legacy_covers(state: &Value, fire: u64) -> bool {
    let baseline = state["installBaselineAt"]
        .as_u64()
        .is_some_and(|at| at >= fire);
    let success = match (
        state["lastSuccessAt"].as_u64(),
        state["lastSuccessFireAt"].as_u64(),
    ) {
        (Some(at), Some(success_fire)) => at >= success_fire && success_fire >= fire,
        _ => false,
    };
    baseline || success
}

#[test]
fn rollback_keeps_the_legacy_runner_from_replaying_a_completed_fire() {
    let f = Fixture::new();
    f.put(
        STATE,
        json!({"agentEnabled":true,"lastSuccessAt":12,"lastSuccessFireAt":10,"unknown":"kept"}),
    );
    let original = f.read(STATE);
    f.apply(IMPORT);
    let stale = f.call(&["rollback"]);
    assert!(stale["carried_success"].is_null());
    // ajob completes the current scheduled fire after import.
    assert_eq!(f.call(&["tick"])[0]["exitCode"], 0);
    let rows = f.json(RECEIPTS)["sample"].clone();
    let fire = rows[0]["scheduledFireAt"].as_u64().unwrap();
    // Restoring the original bytes would let the legacy runner replay it.
    assert!(!legacy_covers(
        &serde_json::from_str(&original).unwrap(),
        fire
    ));
    // The new success invalidates the earlier rollback confirmation.
    let before = f.durable();
    f.reject(&[
        "rollback",
        "--confirm",
        stale["fingerprint"].as_str().unwrap(),
    ]);
    assert_eq!(f.durable(), before);
    let preview = f.call(&["rollback"]);
    assert_eq!(preview["carried_success"]["sample"], fire);
    let confirm = [
        "rollback",
        "--confirm",
        preview["fingerprint"].as_str().unwrap(),
    ];
    assert_eq!(f.call(&confirm)["applied"], true);
    let restored = f.json(STATE);
    assert!(legacy_covers(&restored, fire), "same fire is skipped");
    assert!(
        !legacy_covers(&restored, fire + 7 * 86400),
        "next weekly fire is admitted"
    );
    assert_eq!(restored["agentEnabled"], true);
    assert_eq!(restored["unknown"], "kept");
    assert_eq!(f.json(MARU)["jobs"][0].get("enabled"), None);
    assert!(
        f.json(SCHEDULER)["units"]
            .as_array()
            .unwrap()
            .iter()
            .all(|u| u["owner"] == "maru")
    );
    assert!(!f.root().join(JOBS).exists());
}

#[test]
fn rollback_without_a_new_success_restores_original_bytes() {
    let f = quick();
    let original = f.read(STATE);
    f.apply(IMPORT);
    // A failed manual run proves nothing.
    f.write("fail", "");
    assert!(
        !f.command(&["run", "sample"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let preview = f.call(&["rollback"]);
    assert!(preview["carried_success"].is_null());
    f.call(&[
        "rollback",
        "--confirm",
        preview["fingerprint"].as_str().unwrap(),
    ]);
    assert_eq!(f.read(STATE), original);
}

/// The fixture job, made fast and switchable to fail through a `fail` file.
fn quick() -> Fixture {
    let f = Fixture::new();
    let mut manifest = f.json(MARU);
    manifest["jobs"][0]["program"]["args"] =
        json!(["-c", "test -f fail && exit 3; echo ran >> counter"]);
    f.put(MARU, manifest.clone());
    let mut scheduler = f.json(SCHEDULER);
    for unit in scheduler["units"].as_array_mut().unwrap() {
        unit["observed"] = manifest["jobs"][0].clone();
    }
    f.put(SCHEDULER, scheduler);
    f.put(
        STATE,
        json!({"agentEnabled":true,"lastSuccessAt":12,"lastSuccessFireAt":10,"unknown":"kept"}),
    );
    f
}

fn manual(f: &Fixture, times: usize, ok: bool) {
    if ok {
        let _ = fs::remove_file(f.root().join("fail"));
    } else {
        f.write("fail", "");
    }
    for _ in 0..times {
        let out = f.command(&["run", "sample"]).output().unwrap();
        assert_eq!(out.status.success(), ok);
    }
    let _ = fs::remove_file(f.root().join("fail"));
}

fn sources(f: &Fixture) -> Vec<String> {
    f.json(RECEIPTS)["sample"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["source"].as_str().unwrap().to_owned())
        .collect()
}

/// Roll back and check the independent legacy decision for `fire`.
fn rollback_covers(f: &Fixture, fire: u64) {
    let preview = f.call(&["rollback"]);
    assert_eq!(preview["carried_success"]["sample"], fire);
    let confirm = [
        "rollback",
        "--confirm",
        preview["fingerprint"].as_str().unwrap(),
    ];
    assert_eq!(f.call(&confirm)["applied"], true);
    let restored = f.json(STATE);
    assert!(legacy_covers(&restored, fire), "same fire is skipped");
    assert!(
        !legacy_covers(&restored, fire + 7 * 86400),
        "next fire is admitted"
    );
    assert_eq!(restored["unknown"], "kept");
    assert_eq!(restored["agentEnabled"], true);
}

fn scheduled_success(f: &Fixture) -> u64 {
    let ran = f.call(&["tick"]);
    assert_eq!(ran[0]["exitCode"], 0);
    f.json(".ajob/state.json")["sample"]["lastSuccessFireAt"]
        .as_u64()
        .unwrap()
}

#[test]
fn evicted_scheduled_success_is_still_carried_after_manual_failures() {
    let f = quick();
    f.apply(IMPORT);
    let fire = scheduled_success(&f);
    manual(&f, 100, false);
    let rows = sources(&f);
    assert_eq!(rows.len(), 100);
    assert!(
        rows.iter().all(|s| s == "manual"),
        "scheduled receipt evicted"
    );
    rollback_covers(&f, fire);
}

#[test]
fn manual_successes_after_a_scheduled_success_cover_the_same_fire() {
    let f = quick();
    f.apply(IMPORT);
    let fire = scheduled_success(&f);
    manual(&f, 100, true);
    assert!(sources(&f).iter().all(|s| s == "manual"));
    assert_eq!(
        f.json(".ajob/state.json")["sample"]["lastSuccessFireAt"],
        fire
    );
    rollback_covers(&f, fire);
}

#[test]
fn manual_only_success_and_a_manual_retry_cover_the_fire() {
    let f = quick();
    f.apply(IMPORT);
    manual(&f, 1, true);
    let fire = f.json(".ajob/state.json")["sample"]["lastSuccessFireAt"]
        .as_u64()
        .unwrap();
    assert!(sources(&f).iter().all(|s| s == "manual"));
    rollback_covers(&f, fire);

    // A failed scheduled run followed by a successful manual retry.
    let f = quick();
    f.apply(IMPORT);
    f.write("fail", "");
    assert!(!f.command(&["tick"]).output().unwrap().status.success());
    let failed = f.json(RECEIPTS)["sample"][0]["scheduledFireAt"]
        .as_u64()
        .unwrap();
    manual(&f, 1, true);
    assert_eq!(
        f.json(".ajob/state.json")["sample"]["lastSuccessFireAt"],
        failed
    );
    rollback_covers(&f, failed);
}

#[test]
fn lost_reset_or_contradicted_local_state_blocks_rollback_without_writes() {
    for damage in ["remove job", "empty pair", "older pair"] {
        let f = quick();
        f.apply(IMPORT);
        let fire = scheduled_success(&f);
        let mut states = f.json(".ajob/state.json");
        match damage {
            "remove job" => {
                states.as_object_mut().unwrap().remove("sample");
            }
            "empty pair" => {
                let row = states["sample"].as_object_mut().unwrap();
                row.remove("lastSuccessAt");
                row.remove("lastSuccessFireAt");
            }
            _ => {
                states["sample"]["lastSuccessAt"] = json!(fire - 1);
                states["sample"]["lastSuccessFireAt"] = json!(fire - 2);
            }
        }
        f.put(".ajob/state.json", states);
        let before = f.durable();
        let out = f.command(&["rollback"]).output().unwrap();
        assert!(!out.status.success(), "{damage}");
        let message = String::from_utf8_lossy(&out.stderr);
        let expected = if damage == "remove job" {
            "has no entry"
        } else {
            "does not match"
        };
        assert!(message.contains(expected), "{damage}: {message}");
        assert_eq!(f.durable(), before);
    }
}

#[test]
fn unreadable_original_state_in_the_journal_blocks_rollback_without_writes() {
    for bad in ["{bad", "[1]", r#"{"lastSuccessAt":"x"}"#] {
        let f = quick();
        f.apply(IMPORT);
        let mut journal = f.json(".ajob/recovery.json");
        journal[0]["migration"]["states"]["sample"]["before"] = json!(bad);
        f.put(".ajob/recovery.json", journal);
        let before = f.durable();
        let out = f.command(&["rollback"]).output().unwrap();
        assert!(!out.status.success(), "{bad}");
        let message = String::from_utf8_lossy(&out.stderr);
        assert!(message.contains("cannot be read"), "{bad}: {message}");
        assert_eq!(f.durable(), before);
    }
}

#[test]
fn failed_import_activation_restores_the_original_despite_newer_receipts() {
    let f = quick();
    f.apply(IMPORT);
    scheduled_success(&f);
    f.apply(&["rollback"]);
    // Maru state older than the receipts ajob still holds.
    f.put(
        STATE,
        json!({"agentEnabled":true,"lastSuccessAt":12,"lastSuccessFireAt":10}),
    );
    let original = f.read(STATE);
    let mut scheduler = f.json(SCHEDULER);
    scheduler["failActivation"] = json!("sample");
    f.put(SCHEDULER, scheduler);
    let units = f.json(SCHEDULER)["units"].clone();
    let preview = f.call(IMPORT);
    let out = f
        .command(&[
            "import",
            "maru",
            "--confirm",
            preview["fingerprint"].as_str().unwrap(),
        ])
        .output()
        .unwrap();
    let message = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(message.contains("restored previous state"), "{message}");
    assert_eq!(f.read(STATE), original);
    assert_eq!(
        serde_json::from_value::<Vec<ajob_core::Unit>>(f.json(SCHEDULER)["units"].clone()).unwrap(),
        serde_json::from_value::<Vec<ajob_core::Unit>>(units).unwrap()
    );
    assert!(f.json(".ajob/recovery.json").as_array().unwrap().is_empty());
}

/// Preview and a fresh confirmation attempt both refuse with `expected`, and
/// no durable byte changes.
fn refuses(f: &Fixture, fingerprint: &str, expected: &str) {
    let before = f.durable();
    for args in [&["rollback"][..], &["rollback", "--confirm", fingerprint]] {
        let out = f.command(args).output().unwrap();
        assert!(!out.status.success(), "{args:?}");
        let message = String::from_utf8_lossy(&out.stderr);
        assert!(message.contains(expected), "{args:?}: {message}");
        for step in [
            "keep the original files and backups",
            "both receipt histories",
            "external effects",
            "verify which runner owns the job",
            "before reactivating",
            "never bypass the guard",
        ] {
            assert!(message.contains(step), "{args:?}: {message}");
        }
        assert!(!message.contains("run the job"), "{message}");
        assert_eq!(f.durable(), before, "{args:?}");
    }
}

fn quick_with(initial: Option<Value>) -> Fixture {
    let f = quick();
    match initial {
        Some(state) => f.put(STATE, state),
        None => fs::remove_file(f.root().join(STATE)).unwrap(),
    }
    f
}

#[test]
fn incoherent_local_pair_blocks_rollback_without_writes() {
    for pair in [
        json!({"lastSuccessFireAt":500}),
        json!({"lastSuccessAt":500}),
        json!({"lastSuccessAt":400,"lastSuccessFireAt":500}),
    ] {
        let f = quick();
        f.apply(IMPORT);
        manual(&f, 1, false);
        let fingerprint = f.call(&["rollback"])["fingerprint"].clone();
        let mut states = f.json(".ajob/state.json");
        let row = states["sample"].as_object_mut().unwrap();
        row.remove("lastSuccessAt");
        row.remove("lastSuccessFireAt");
        row.extend(pair.as_object().unwrap().clone());
        f.put(".ajob/state.json", states);
        refuses(&f, fingerprint.as_str().unwrap(), "does not match");
    }
}

#[test]
fn erased_success_after_eviction_and_a_new_failure_blocks_rollback() {
    // AC4: success, 100 manual failures, state lost, one more failure.
    let initials = [
        None,
        Some(json!({"agentEnabled":true,"lastSuccessAt":12,"lastSuccessFireAt":10})),
    ];
    for initial in initials {
        for damage in ["delete", "stale copy"] {
            let f = quick_with(initial.clone());
            f.apply(IMPORT);
            let imported = f.read(".ajob/state.json");
            scheduled_success(&f);
            manual(&f, 100, false);
            assert!(sources(&f).iter().all(|s| s == "manual"), "success evicted");
            let fingerprint = f.call(&["rollback"])["fingerprint"].clone();
            match damage {
                "delete" => fs::remove_file(f.root().join(".ajob/state.json")).unwrap(),
                _ => f.write(".ajob/state.json", &imported),
            }
            manual(&f, 1, false);
            refuses(&f, fingerprint.as_str().unwrap(), "does not match");
        }
    }
}

#[test]
fn genuine_failures_without_success_restore_original_bytes() {
    // AC4 control: 100 and 101 failures with intact evidence.
    for runs in [100, 101] {
        let f = quick();
        let original = f.read(STATE);
        f.apply(IMPORT);
        manual(&f, runs, false);
        let preview = f.call(&["rollback"]);
        assert!(preview["carried_success"].is_null());
        f.call(&[
            "rollback",
            "--confirm",
            preview["fingerprint"].as_str().unwrap(),
        ]);
        assert_eq!(f.read(STATE), original, "{runs}");
    }
}

#[test]
fn missing_or_empty_evidence_blocks_rollback() {
    for case in ["no entry", "missing job", "reset entry"] {
        let f = quick();
        f.apply(IMPORT);
        scheduled_success(&f);
        let fingerprint = f.call(&["rollback"])["fingerprint"].clone();
        let expected = match case {
            "no entry" => {
                let mut journal = f.json(".ajob/recovery.json");
                journal[0]["evidence"]
                    .as_object_mut()
                    .unwrap()
                    .remove("sample");
                f.put(".ajob/recovery.json", journal);
                "does not cover exactly the migrated jobs"
            }
            "missing job" => {
                let mut states = f.json(".ajob/state.json");
                states.as_object_mut().unwrap().remove("sample");
                f.put(".ajob/state.json", states);
                "no entry"
            }
            _ => {
                let mut states = f.json(".ajob/state.json");
                states["sample"] = json!({});
                f.put(".ajob/state.json", states);
                "does not match"
            }
        };
        refuses(&f, fingerprint.as_str().unwrap(), expected);
    }
}

fn maru_receipt(fire: u64, at: u64) -> Value {
    json!([{"requestId":"req","runId":"maru","source":"calendar","jobRevision":"old",
        "scheduledFireAt":fire,"admittedAt":fire,"finishedAt":at,
        "verificationOutcome":"opaque","processOutcome":"exited","exitCode":0,"ledgerRecorded":true}])
}

#[test]
fn a_pre_import_receipt_alone_never_becomes_a_new_success() {
    // While it covers the most recent due fire, restoring would drop that
    // coverage, so rollback refuses.
    let f = Fixture::new();
    f.put(
        ".maru/jobs-state/sample.receipts.json",
        maru_receipt(3999999999, 4000000000),
    );
    f.apply(IMPORT);
    let fingerprint = f.call(&["tick"]);
    assert_eq!(fingerprint, json!([]));
    let preview_err = f.command(&["rollback"]).output().unwrap();
    assert!(!preview_err.status.success());
    refuses(&f, "stale", "does not record");

    // Once the receipt no longer covers the most recent due fire, the
    // original bytes, including absence, are restored unchanged.
    let f = Fixture::new();
    f.put(
        ".maru/jobs-state/sample.receipts.json",
        maru_receipt(1000, 1005),
    );
    f.apply(IMPORT);
    let preview = f.call(&["rollback"]);
    assert!(preview["carried_success"].is_null());
    f.call(&[
        "rollback",
        "--confirm",
        preview["fingerprint"].as_str().unwrap(),
    ]);
    assert!(!f.root().join(STATE).exists());
}

#[test]
fn reimport_starts_fresh_evidence() {
    let f = quick();
    f.apply(IMPORT);
    let fire = scheduled_success(&f);
    rollback_covers(&f, fire);
    let carried = f.read(STATE);
    // The previous import's success does not count for the new one.
    f.apply(IMPORT);
    let journal = f.json(".ajob/recovery.json");
    assert_eq!(journal[0]["evidence"]["sample"]["best"], Value::Null);
    let preview = f.call(&["rollback"]);
    assert!(preview["carried_success"].is_null());
    f.call(&[
        "rollback",
        "--confirm",
        preview["fingerprint"].as_str().unwrap(),
    ]);
    assert_eq!(f.read(STATE), carried);
}

#[test]
fn independent_jobs_carry_only_their_own_success() {
    let f = two_jobs();
    let mut manifest = f.json(MARU);
    for job in manifest["jobs"].as_array_mut().unwrap() {
        if matches!(job["id"].as_str(), Some("sample" | "other")) {
            job["program"]["args"] = json!(["-c", "true"]);
        }
    }
    f.put(MARU, manifest.clone());
    let mut scheduler = f.json(SCHEDULER);
    for unit in scheduler["units"].as_array_mut().unwrap() {
        let id = unit["id"].clone();
        unit["observed"] = manifest["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["id"] == id)
            .unwrap()
            .clone();
    }
    f.put(SCHEDULER, scheduler);
    f.apply(IMPORT);
    assert_eq!(f.call(&["run", "sample"])["exitCode"], 0);
    let preview = f.call(&["rollback"]);
    assert!(preview["carried_success"]["sample"].is_u64());
    assert!(preview["carried_success"]["other"].is_null());
    f.call(&[
        "rollback",
        "--confirm",
        preview["fingerprint"].as_str().unwrap(),
    ]);
    assert!(!f.root().join(".maru/jobs-state/other.json").exists());
}

#[test]
fn interrupted_terminal_publication_converges_without_replay() {
    // AC6: rebuild each durable prefix of record(): finished receipt, then
    // journal evidence, then job state, then the settled marker.
    for step in 0..3 {
        let f = quick();
        f.apply(IMPORT);
        let journal_before = f.read(".ajob/recovery.json");
        let state_before = f.read(".ajob/state.json");
        let fire = scheduled_success(&f);
        let journal_after = f.read(".ajob/recovery.json");
        assert_ne!(journal_after, journal_before);
        let mut ledger = f.json(RECEIPTS);
        ledger["sample"][0]["ledgerRecorded"] = json!(false);
        f.put(RECEIPTS, ledger);
        if step < 1 {
            f.write(".ajob/recovery.json", &journal_before);
        }
        if step < 2 {
            f.write(".ajob/state.json", &state_before);
        }
        // An unsettled receipt blocks rollback.
        let before = f.durable();
        assert!(!f.command(&["rollback"]).output().unwrap().status.success());
        assert_eq!(f.durable(), before);
        // The next scheduled request reconciles the receipt, then skips the
        // fire it covers.
        outcome(&f, &["exec", "sample"], "deduplicated");
        assert_eq!(f.read("counter"), "ran\n");
        assert_eq!(f.read(".ajob/recovery.json"), journal_after, "step {step}");
        assert_eq!(f.json(RECEIPTS)["sample"][0]["ledgerRecorded"], true);
        rollback_covers(&f, fire);
    }
}

#[test]
fn a_latest_success_not_tied_to_the_installed_job_fails_closed() {
    // A: `last` stronger than `best`, incoherent, or without any `best`.
    for case in ["stronger", "incoherent", "no best"] {
        let f = quick();
        f.apply(IMPORT);
        let fire = scheduled_success(&f);
        let at = f.json(".ajob/state.json")["sample"]["lastSuccessAt"]
            .as_u64()
            .unwrap();
        let (last_fire, last_at) = match case {
            "stronger" => (fire + 7 * 86400, at + 7 * 86400),
            "incoherent" => (fire + 10, fire + 5),
            _ => (fire, at),
        };
        let mut journal = f.json(".ajob/recovery.json");
        let evidence = &mut journal[0]["evidence"]["sample"];
        evidence["last"] = json!({"fire":last_fire,"at":last_at});
        if case == "no best" {
            evidence["best"] = Value::Null;
        }
        f.put(".ajob/recovery.json", journal);
        let mut states = f.json(".ajob/state.json");
        states["sample"]["lastSuccessFireAt"] = json!(last_fire);
        states["sample"]["lastSuccessAt"] = json!(last_at);
        f.put(".ajob/state.json", states);
        refuses(&f, "stale", "cannot be tied to the installed job");
    }
}

#[test]
fn a_receipt_already_in_the_seed_follows_the_due_fire_rule() {
    // D: a success from before a re-import, kept in ajob's state and the
    // seed but absent from Maru's state.
    let f = quick();
    f.apply(IMPORT);
    scheduled_success(&f);
    f.apply(&["rollback"]);
    f.put(
        STATE,
        json!({"agentEnabled":true,"lastSuccessAt":12,"lastSuccessFireAt":10}),
    );
    f.apply(IMPORT);
    refuses(&f, "stale", "does not record");
}

#[test]
fn every_old_import_journal_refuses_with_manual_guidance() {
    // AC7: no inference from snapshots, receipts, wall time or flags.
    for kind in [
        "unapplied",
        "applied",
        "applied after a run",
        "interrupted rollback",
        "stored carry",
    ] {
        for missing in ["nothing", "state", "receipts", "state and receipts"] {
            let f = quick();
            f.apply(IMPORT);
            if kind == "applied after a run" || kind == "stored carry" {
                scheduled_success(&f);
            }
            let mut journal = f.json(".ajob/recovery.json");
            let best = journal[0]["evidence"]["sample"]["best"].clone();
            journal[0].as_object_mut().unwrap().remove("evidence");
            match kind {
                "unapplied" => journal[0]["applied"] = json!(false),
                "interrupted rollback" => {
                    journal[0]["applied"] = json!(false);
                    journal[0]["carried"] = json!({});
                }
                "stored carry" => {
                    journal[0]["applied"] = json!(false);
                    journal[0]["carried"] = json!({"sample": best});
                }
                _ => {}
            }
            f.put(".ajob/recovery.json", journal);
            if missing.contains("state") {
                let _ = fs::remove_file(f.root().join(".ajob/state.json"));
            }
            if missing.contains("receipts") {
                let _ = fs::remove_file(f.root().join(RECEIPTS));
            }
            refuses(
                &f,
                "stale",
                "journaled before ajob recorded success evidence",
            );
        }
    }
}

#[test]
fn invalid_success_evidence_refuses_rollback() {
    for case in [
        "revision",
        "inverted best",
        "best without last",
        "carried differs",
        "unexpected carried job",
        "missing decision",
        "applied with decision",
        "missing projection",
        "extra job",
        "missing migrated state",
        "missing selected job",
        "version",
    ] {
        let f = quick();
        f.apply(IMPORT);
        scheduled_success(&f);
        let mut journal = f.json(".ajob/recovery.json");
        let record = &mut journal[0]["evidence"]["sample"];
        let expected = match case {
            "revision" => {
                record["revision"] = json!("0".repeat(64));
                "not bound to its installed revision"
            }
            "inverted best" => {
                let fire = record["best"]["fire"].as_u64().unwrap();
                record["best"]["at"] = json!(fire - 1);
                "inconsistent strongest success"
            }
            "best without last" => {
                record["last"] = Value::Null;
                "inconsistent strongest success"
            }
            "version" => {
                record["version"] = json!(99);
                "unsupported version"
            }
            "extra job" => {
                journal[0]["evidence"]["extra"] = record.clone();
                "does not cover exactly the migrated jobs"
            }
            "missing migrated state" => {
                journal[0]["migration"]["states"] = json!({});
                "does not cover exactly the migrated jobs"
            }
            "missing selected job" => {
                journal[0]["selected"] = json!([]);
                "does not cover exactly the migrated jobs"
            }
            "missing projection" => {
                journal[0]["migration"]["jobs"]["after"] = json!("schema = 2\njobs = []");
                "missing from the installed declarations"
            }
            "missing decision" => {
                journal[0]["applied"] = json!(false);
                "no rollback decision"
            }
            "applied with decision" | "unexpected carried job" => {
                let best = record["best"].clone();
                journal[0]["carried"] = json!({"sample":best});
                if case == "unexpected carried job" {
                    journal[0]["applied"] = json!(false);
                    journal[0]["carried"]["extra"] = best;
                }
                "journaled decision differs"
            }
            _ => {
                journal[0]["applied"] = json!(false);
                journal[0]["carried"] = json!({});
                "journaled decision differs"
            }
        };
        f.put(".ajob/recovery.json", journal);
        refuses(&f, "stale", expected);
    }
}

#[test]
fn incomplete_no_success_record_cannot_authorize_recovery() {
    for field in ["best", "last"] {
        let f = quick();
        f.apply(IMPORT);
        let mut journal = f.json(".ajob/recovery.json");
        journal[0]["applied"] = json!(false);
        let record = journal[0]["evidence"]["sample"].as_object_mut().unwrap();
        assert_eq!(record.remove(field), Some(Value::Null));
        f.put(".ajob/recovery.json", journal);
        refuses(&f, "stale", "Invalid recovery journal");
    }
}

#[test]
fn recovery_revalidates_evidence_before_reusing_a_saved_decision() {
    let f = quick();
    f.apply(IMPORT);
    scheduled_success(&f);
    let mut journal = f.json(".ajob/recovery.json");
    let best = journal[0]["evidence"]["sample"]["best"].clone();
    journal[0]["applied"] = json!(false);
    journal[0]["carried"] = json!({"sample":best});
    journal[0]["evidence"]["sample"]["revision"] = json!("0".repeat(64));
    f.put(".ajob/recovery.json", journal);
    refuses(&f, "stale", "not bound to its installed revision");
}

#[test]
fn a_deleted_original_state_during_recovery_refuses() {
    let f = quick();
    f.apply(IMPORT);
    let mut journal = f.json(".ajob/recovery.json");
    journal[0]["applied"] = json!(false);
    journal[0]["carried"] = json!({});
    f.put(".ajob/recovery.json", journal);
    fs::remove_file(f.root().join(STATE)).unwrap();
    refuses(&f, "stale", "original Maru state file is missing");

    // An original that was absent stays a valid intermediate state.
    let f = quick_with(None);
    f.apply(IMPORT);
    let mut journal = f.json(".ajob/recovery.json");
    journal[0]["applied"] = json!(false);
    journal[0]["carried"] = json!({});
    f.put(".ajob/recovery.json", journal);
    fs::remove_file(f.root().join(STATE)).unwrap();
    f.apply(&["rollback"]);
    assert!(!f.root().join(STATE).exists());
}

#[test]
fn a_new_interrupted_rollback_resumes_from_its_decision() {
    let f = quick();
    f.apply(IMPORT);
    let fire = scheduled_success(&f);
    let preview = f.call(&["rollback"]);
    // Rebuild the prefix after the rollback decision was journaled.
    let mut journal = f.json(".ajob/recovery.json");
    let best = journal[0]["evidence"]["sample"]["best"].clone();
    journal[0]["applied"] = json!(false);
    journal[0]["carried"] = json!({"sample": best});
    f.put(".ajob/recovery.json", journal);
    assert_ne!(f.call(&["rollback"])["fingerprint"], preview["fingerprint"]);
    let restored = {
        f.apply(&["rollback"]);
        f.json(STATE)
    };
    assert!(legacy_covers(&restored, fire));
    assert!(!legacy_covers(&restored, fire + 7 * 86400));
}
