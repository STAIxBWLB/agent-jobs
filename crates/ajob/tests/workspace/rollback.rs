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
    let success = f.json(".ajob/state.json")["sample"].clone();
    f.apply(&["rollback"]);
    assert!(!f.root().join(STATE).exists());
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
