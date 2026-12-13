use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::Path,
    process::{Command, Output, Stdio},
};
use tempfile::TempDir;

const AJOB: &str = env!("CARGO_BIN_EXE_ajob");
const JOBS: &str = ".ajob/jobs.toml";
const MARU: &str = ".maru/jobs.json";
const SCHEDULER: &str = ".ajob/scheduler.json";
const RECEIPTS: &str = ".ajob/receipts.json";
const STATE: &str = ".maru/jobs-state/sample.json";
const SECRET: &str = "fixture-secret-do-not-log";

struct Fixture(TempDir);
impl Fixture {
    fn new() -> Self {
        let f = Self(tempfile::tempdir().unwrap());
        fs::create_dir_all(f.root().join(".maru/jobs-state")).unwrap();
        fs::create_dir(f.root().join(".ajob")).unwrap();
        fs::create_dir(f.root().join("home")).unwrap();
        f.write(MARU, include_str!("../../../tests/fixtures/jobs.json"));
        let job = &f.json(MARU)["jobs"][0];
        let hash = format!(
            "{:x}",
            Sha256::digest(
                f.root()
                    .canonicalize()
                    .unwrap()
                    .as_os_str()
                    .as_encoded_bytes()
            )
        );
        let units: Vec<_> = ["", "guard."]
            .into_iter()
            .map(|prefix| {
                json!({
                    "id":"sample", "guard":!prefix.is_empty(), "owner":"maru",
                    "label":format!("com.maru.job.{prefix}sample.{}", &hash[..8]), "active":true,
                    "contents":format!("old plist with {SECRET}"),"observed":job
                })
            })
            .collect();
        f.put(SCHEDULER, json!({"units":units}));
        f
    }
    fn root(&self) -> &Path {
        self.0.path()
    }
    fn write(&self, file: &str, text: &str) {
        fs::write(self.root().join(file), text).unwrap();
    }
    fn put(&self, file: &str, value: Value) {
        self.write(file, &value.to_string());
    }
    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.root().join(file)).unwrap()
    }
    fn json(&self, file: &str) -> Value {
        serde_json::from_str(&self.read(file)).unwrap()
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(AJOB);
        command
            .arg("--workspace")
            .arg(self.root())
            .args(args)
            .env("HOME", self.root().canonicalize().unwrap().join("home"))
            .env("WORKSPACE_CONFIG", "inherited")
            .env("MARU_SCHEDULED_JOB_ID", "inherited")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }
    fn call(&self, args: &[&str]) -> Value {
        let out = self.command(args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        output(out)
    }
    fn reject(&self, args: &[&str]) {
        let out = self.command(args).output().unwrap();
        assert!(!out.status.success(), "{args:?}");
        check_redaction(&out);
    }
    fn apply(&self, args: &[&str]) -> Value {
        let preview = self.call(args);
        let fingerprint = preview["fingerprint"].as_str().unwrap();
        self.call(&[args, &["--confirm", fingerprint]].concat())
    }
}

fn check_redaction(out: &Output) {
    for bytes in [&out.stdout, &out.stderr] {
        assert!(!String::from_utf8_lossy(bytes).contains(SECRET));
    }
}

fn output(out: Output) -> Value {
    check_redaction(&out);
    serde_json::from_slice(&out.stdout).unwrap()
}

const IMPORT: &[&str] = &["import", "maru"];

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
fn explicit_install_is_repeatable() {
    let f = external();
    assert_eq!(f.apply(&["install"])["applied"], true);
    let active = f.read(SCHEDULER);
    assert_eq!(f.apply(&["install"])["applied"], false);
    assert_eq!(active, f.read(SCHEDULER));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for file in [".ajob/state.json", ".ajob/recovery.json"] {
            assert_eq!(
                fs::metadata(f.root().join(file))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }
}

#[test]
fn invalid_schema_schedule_or_id_is_rejected() {
    let f = Fixture::new();
    let original = f.json(MARU);
    for (field, value) in [
        ("/schema", json!(1)),
        ("/schema", json!(3)),
        ("/jobs/0/id", json!("../outside")),
        ("/jobs/0/id", json!("paused")),
        ("/jobs/0/schedule/hour", json!(24)),
        ("/jobs/0/schedule/minute", json!(60)),
        ("/jobs/0/schedule/daysOfWeek", json!([1, 1])),
        ("/jobs/0/schedule/daysOfWeek", json!([7])),
        ("/jobs/0/schedule/recoveryIntervalSeconds", json!(0)),
    ] {
        let mut v = original.clone();
        *v.pointer_mut(field).unwrap() = value;
        f.put(MARU, v);
        f.reject(IMPORT);
    }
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

fn standalone(command: &str) -> Fixture {
    let f = Fixture::new();
    f.put(SCHEDULER, json!({"units":[]}));
    f.write(
        JOBS,
        &format!(
            r#"schema = 2
[[jobs]]
id = "explicit"
agentId = "test"
title = "Explicit schedule"
program = {{command = "{command}"}}
schedule = {{hour = 0, minute = 0, recoveryIntervalSeconds = 60, runAtLoad = true}}
logs = {{dir = "logs"}}
"#
        ),
    );
    f
}

#[test]
fn install_and_start_bind_confirmation_to_action_declaration_and_workspace() {
    let f = standalone("/usr/bin/false");
    let other = standalone("/usr/bin/false");
    let plan = f.call(&["install"]);
    let hash = plan["fingerprint"].as_str().unwrap();
    let args = ["install", "--confirm", hash];
    other.reject(&args);
    f.reject(&["start", "--confirm", hash]);
    f.write(JOBS, &f.read(JOBS).replace("Explicit schedule", "Edited"));
    f.reject(&args);
    assert_eq!(f.json(SCHEDULER)["units"], json!([]));
    assert_eq!(f.apply(&["start"])["selected"], json!(["explicit"]));
    let out = f.command(&["exec", "explicit"]).output().unwrap();
    assert!(!out.status.success());
    let receipt = output(out);
    assert_eq!(receipt["processOutcome"], "exited");
    assert_eq!(receipt["exitCode"], 1);
    assert_eq!(receipt["source"], "calendar");
    assert!(f.json(".ajob/state.json")["explicit"]["lastSuccessAt"].is_null());
}

#[test]
fn spawn_failure_is_recorded_without_command_text() {
    let f = standalone("/nonexistent/fixture-secret-do-not-log");
    f.apply(&["install"]);
    let out = f.command(&["run", "explicit"]).output().unwrap();
    assert!(!out.status.success());
    let receipt = output(out);
    assert_eq!(receipt["processOutcome"], "failed");
    assert!(receipt["exitCode"].is_null());
    assert!(!f.read(RECEIPTS).contains(SECRET));
}

fn external() -> Fixture {
    let f = Fixture::new();
    let mut manifest = f.json(MARU);
    let mut job = manifest["jobs"].as_array_mut().unwrap().remove(0);
    f.put(MARU, manifest);
    job["externalLabel"] = json!("org.example.sample");
    job["externalGuard"] = json!("org.example.guard");
    let mut scheduler = f.json(SCHEDULER);
    for (i, label) in ["org.example.sample", "org.example.guard"]
        .iter()
        .enumerate()
    {
        let unit = &mut scheduler["units"][i];
        unit["owner"] = json!("external");
        unit["label"] = json!(label);
        unit["observed"] = job.clone();
    }
    f.put(SCHEDULER, scheduler);
    let jobs: ajob_core::Jobs = serde_json::from_value(json!({"schema":2,"jobs":[job]})).unwrap();
    f.write(JOBS, &toml::to_string(&jobs).unwrap());
    f
}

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
fn disabled_retired_and_legacy_ids_cannot_enter_through_install_or_start() {
    for change in ["enabled = false", "retired = true", ""] {
        let f = standalone("/usr/bin/true");
        let id = if change.is_empty() {
            "paused"
        } else {
            "explicit"
        };
        let jobs = f
            .read(JOBS)
            .replace("explicit", id)
            .replace("[[jobs]]", &format!("[[jobs]]\n{change}"));
        f.write(JOBS, &jobs);
        for command in ["install", "start"] {
            assert_eq!(f.apply(&[command])["selected"], json!([]));
        }
        f.reject(&["run", id]);
        f.reject(&["exec", id]);
        assert_eq!(f.json(SCHEDULER)["units"], json!([]));
    }
}

#[test]
fn external_ownership_requires_the_exact_declared_units_and_no_drift_on_rollback() {
    let f = external();
    let original = f.json(SCHEDULER);
    let mut changed = original.clone();
    changed["units"][1]["label"] = json!("other");
    f.put(SCHEDULER, changed);
    assert_eq!(f.call(&["install"])["selected"], json!([]));
    f.put(SCHEDULER, original);
    f.apply(&["install"]);
    let plan = f.call(&["rollback"]);
    assert_eq!(plan["selected"], json!(["sample"]));
    let mut now = f.json(SCHEDULER);
    now["units"][0]["disabled"] = json!(true);
    f.put(SCHEDULER, now.clone());
    f.reject(&[
        "rollback",
        "--confirm",
        plan["fingerprint"].as_str().unwrap(),
    ]);
    assert_eq!(f.json(SCHEDULER), now);
}

#[test]
fn malformed_inputs_never_echo_environment_values() {
    let f = Fixture::new();
    let mut legacy = f.json(MARU);
    legacy["jobs"][0]["program"]["env"]["TEST_TOKEN"] = json!({SECRET:SECRET});
    f.put(MARU, legacy);
    f.reject(IMPORT);
    let f = Fixture::new();
    f.put(SCHEDULER, json!({"units":[{"owner":SECRET}]}));
    f.reject(IMPORT);
}

#[test]
fn explicit_agent_id_sets_the_child_marker() {
    let f = standalone("/bin/sh");
    f.write(
        JOBS,
        &f.read(JOBS).replace(
            "command = \"/bin/sh\"",
            r#"command = "/bin/sh", args = ["-c", "echo $MARU_SCHEDULED_JOB_ID > marker"]"#,
        ),
    );
    f.apply(&["install"]);
    f.call(&["exec", "explicit"]);
    assert_eq!(f.read("marker").trim(), "explicit");
}

#[test]
fn admission_does_not_wait_for_a_child_or_publish_an_early_success() {
    const TEST_NAME: &str = "admission_does_not_wait_for_a_child_or_publish_an_early_success";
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
    jobs.jobs[0].program.args = vec![
        "--exact".into(),
        TEST_NAME.into(),
        "--test-threads=1".into(),
    ];
    jobs.jobs[0]
        .program
        .env
        .insert("AJOB_TEST_LOCK_PROBE".into(), "yes".into());
    f.write(JOBS, &toml::to_string(&jobs).unwrap());
    f.apply(&["install"]);
    f.call(&["run", "explicit"]);
    assert_eq!(f.read("observed"), "yes");
}

#[test]
fn failed_guard_execution_preserves_the_previous_success() {
    let f = external();
    let mut jobs: ajob_core::Jobs = toml::from_str(&f.read(JOBS)).unwrap();
    jobs.jobs[0].program.args = vec!["-c".into(), "exit 42".into()];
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

#[cfg(unix)]
#[test]
fn child_resolves_commands_arguments_environment_and_log_directory() {
    use std::os::unix::fs::symlink;

    for (command, link) in [("~/bin/shell", "home/bin/shell"), ("shell", "shell")] {
        let f = standalone(command);
        fs::create_dir(f.root().join("home/bin")).unwrap();
        symlink("/bin/sh", f.root().join(link)).unwrap();
        f.write(
            "script",
            r#"
printf '%s\n' "$HOME" "$WORKSPACE_CONFIG" "$PATHS" "$LITERAL" "$@" > observed
echo output
"#,
        );
        let mut jobs: ajob_core::Jobs = toml::from_str(&f.read(JOBS)).unwrap();
        let job = &mut jobs.jobs[0];
        job.logs.dir = "~/logs/demo".into();
        job.program.env.extend([
            ("PATHS".into(), "~:~/bin::~//tools:/bin".into()),
            (
                "LITERAL".into(),
                "12:30:https://example.test/path:~user".into(),
            ),
            ("WORKSPACE_CONFIG".into(), "declared".into()),
        ]);
        job.program.args = [
            "script",
            "~",
            "~//docs",
            "run",
            "a/b",
            ".config",
            "--flag=x/y",
            "https://example.test/a",
            "~user",
            "/absolute",
        ]
        .map(String::from)
        .into();
        f.write(JOBS, &toml::to_string(&jobs).unwrap());
        f.apply(&["install"]);
        f.call(&["run", "explicit"]);
        let root = f.root().canonicalize().unwrap();
        let root = root.display();
        let home = format!("{root}/home");
        assert_eq!(
            f.read("observed"),
            format!(
                "{home}\n{root}/workspace.config.yaml\n{home}:{home}/bin::{home}/tools:/bin\n12:30:https://example.test/path:~user\n{home}\n{home}/docs\nrun\n{root}/a/b\n{root}/.config\n--flag=x/y\nhttps://example.test/a\n~user\n/absolute\n"
            )
        );
        assert_eq!(f.read("home/logs/demo/stdout.log"), "output\n");
    }
}

#[cfg(unix)]
#[test]
fn child_logs_are_private_append_only_and_separate_from_receipts_and_status() {
    use std::os::unix::fs::PermissionsExt;
    let f = standalone("/bin/sh");
    let mut jobs: ajob_core::Jobs = toml::from_str(&f.read(JOBS)).unwrap();
    jobs.jobs[0].program.args = vec!["-c".into(), "echo out-$TOKEN; echo err-$TOKEN >&2".into()];
    jobs.jobs[0]
        .program
        .env
        .insert("TOKEN".into(), SECRET.into());
    f.write(JOBS, &toml::to_string(&jobs).unwrap());
    f.apply(&["install"]);
    f.call(&["run", "explicit"]);
    // Existing permissive output files must be private before the next append.
    fs::set_permissions(
        f.root().join("logs/stderr.log"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    f.call(&["exec", "explicit"]);
    for (file, stream) in [("logs/stdout.log", "out"), ("logs/stderr.log", "err")] {
        let mode = fs::metadata(f.root().join(file))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(f.read(file), format!("{stream}-{SECRET}\n").repeat(2));
    }
    f.call(&["status"]);
    f.reject(&["doctor"]);
    assert!(!f.read(RECEIPTS).contains(SECRET));
    assert!(!f.read(".ajob/state.json").contains(SECRET));
}

#[cfg(unix)]
#[test]
fn child_log_open_failure_records_failure_before_spawn() {
    use std::os::unix::fs::symlink;
    for file in ["stdout.log", "stderr.log", "directory", "hardlink"] {
        let f = external();
        f.apply(&["install"]);
        f.write("target-file", SECRET);
        if file == "directory" {
            f.write("logs", "file in the way");
        } else {
            fs::create_dir(f.root().join("logs")).unwrap();
            let target = f.root().join("target-file");
            if file == "hardlink" {
                fs::hard_link(target, f.root().join("logs/stdout.log")).unwrap();
            } else {
                symlink(target, f.root().join("logs").join(file)).unwrap();
            }
        }
        let out = f.command(&["run", "sample"]).output().unwrap();
        assert!(!out.status.success());
        let row = output(out);
        assert_eq!(row["processOutcome"], "failed");
        assert_eq!(row["ledgerRecorded"], true);
        assert!(row["startedAt"].is_null() && row["child"].is_null() && row["exitCode"].is_null());
        assert_eq!(row, f.json(RECEIPTS)["sample"][0]);
        assert!(!f.root().join("counter").exists());
        assert_eq!(f.read("target-file"), SECRET);
    }
}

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

fn outcome(f: &Fixture, args: &[&str], expected: &str) -> Value {
    let out = f.command(args).output().unwrap();
    assert!(!out.status.success());
    let row = output(out);
    assert_eq!(row["processOutcome"], expected);
    assert!(row["child"].is_null() && row["startedAt"].is_null() && row["exitCode"].is_null());
    row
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
    for outcome in ["running", "admitted", "interrupted", "failed", "unexpected"] {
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
            error.contains("child identity") && error.contains("logs"),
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
