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
    assert!(latest["blocked"].is_string());
    assert!(latest["declaration_hash"].is_string());
    for _ in 0..2 {
        f.reject(&[
            "import",
            "maru",
            "--confirm",
            latest["fingerprint"].as_str().unwrap(),
        ]);
    }
    assert_eq!(f.read(MARU), original);
    assert_eq!(f.read(SCHEDULER), s);
    assert!(!f.root().join(JOBS).exists());
    assert!(!f.root().join(".ajob/recovery.json").exists());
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
    assert_eq!(ledger["sample"].as_array().unwrap().len(), 1);
    let row = &ledger["sample"][0];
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
    assert_eq!(ledger["blocked"], json!([pending]));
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
