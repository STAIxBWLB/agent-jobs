use super::termination::{stopped, until};
use super::*;
use std::os::unix::process::ExitStatusExt;

// The same fake admission and secret wrappers as single-program jobs. Only
// the private step logs may contain the value the wrapper gives the payload.
fn pipeline(heavy: bool, job_limit: &str, work_options: &str, body: &str) -> Fixture {
    let f = declared(
        heavy,
        &format!(
            r#"echo "$1" >> launched
echo "$TOKEN"
echo "$TOKEN" >&2
{body}"#
        ),
        "",
    );
    let mut jobs = format!(
        r#"schema = 2
[[jobs]]
id = "explicit"
title = "Synthetic limited job"
heavy = {heavy}
{job_limit}
schedule = {{ cron = "0 0 * * *", timeZone = "UTC", recoveryMode = "missedFire", recoveryIntervalSeconds = 30 }}
logs = {{ dir = "logs" }}
"#
    );
    for (id, options) in [
        ("prepare", r#"skipUnchanged = { paths = ["payload"] }"#),
        ("work", work_options),
        ("finish", ""),
    ] {
        jobs.push_str(&format!(
            r#"[[jobs.steps]]
id = "{id}"
program = {{ command = "payload", args = ["{id}"], env = {{ PRIVATE = "{SECRET}" }}, secretEnv = {{ TOKEN = "sample/vars#KEY", OTHER = "sample/value" }} }}
{options}
"#
        ));
    }
    f.write(JOBS, &jobs);
    let plan = f.apply(INSTALL);
    assert_eq!(plan["steps"]["explicit"].as_array().unwrap().len(), 3);
    assert!(!plan.to_string().contains("sample/vars"));
    assert!(!f.root().join("calls").exists());
    f
}

#[test]
fn deferral_consumes_the_fire_without_starting_any_step_or_resolving_secrets() {
    let f = pipeline(true, "", "", "exit 0");
    let rows = deferred(&f, TICK);
    assert_eq!(rows[0]["processOutcome"], "deferred");
    assert_eq!(rows[0]["exitCode"], 75);
    let steps = rows[0]["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 3);
    for step in steps {
        assert_eq!(step["outcome"], "not_started");
        assert!(step["startedAt"].is_null());
    }
    let mut state = f.json(".ajob/state.json");
    // Make the recovery interval elapse without sleeping or changing the fire.
    state["explicit"]["lastRunAt"] = json!(1);
    f.put(".ajob/state.json", state);
    assert_eq!(invoke(&f, TICK, "pass", true), json!([]));
    assert_eq!(f.read("calls"), "admit\n");
    assert!(!f.root().join("logs").exists());

    let row = invoke(&f, RUN, "pass", true);
    assert_eq!(row["exitCode"], 0);
    assert_eq!(f.read("launched"), "prepare\nwork\nfinish\n");
    assert_eq!(
        f.read("calls"),
        format!("admit\nadmit\n{}", "secrets\npayload\n".repeat(3))
    );
    for id in ["prepare", "work", "finish"] {
        let log = format!("logs/{id}.log");
        assert_eq!(f.read(&log), format!("{SECRET}\n{SECRET}\n"));
        assert_eq!(
            fs::metadata(f.root().join(log))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}

#[test]
fn a_step_exiting_75_is_a_payload_failure_under_one_admission() {
    let f = pipeline(
        true,
        "",
        r#"onFailure = "continue""#,
        r#"if [ "$1" = work ]; then exit 75; fi"#,
    );
    let row = invoke(&f, EXEC, "pass", false);
    assert_eq!(row["processOutcome"], "exited");
    assert_eq!(row["exitCode"], 75);
    assert_eq!(row["steps"][1]["exitCode"], 75);
    assert_eq!(f.read("launched"), "prepare\nwork\nfinish\n");
    assert_eq!(f.read("calls").matches("admit").count(), 1);
}

#[test]
fn skipped_and_cooling_steps_do_not_resolve_secrets_or_leak_values_in_status() {
    let f = pipeline(
        false,
        "",
        r#"cooldown = { exitCodes = [42], seconds = 3600 }"#,
        r#"if [ "$1" = work ]; then exit 42; fi"#,
    );
    let first = invoke(&f, RUN, "pass", false);
    assert_eq!(first["steps"][1]["exitCode"], 42);
    let next = invoke(&f, RUN, "pass", false);
    assert_eq!(next["steps"][0]["outcome"], "skipped_unchanged");
    assert_eq!(next["steps"][1]["outcome"], "cooling_down");
    assert_eq!(next["steps"][2]["outcome"], "not_started");
    assert_eq!(f.read("calls"), "secrets\npayload\n".repeat(2));
    let status = f.call(&["--scheduler", "systemd", "status"]);
    assert_eq!(status["steps"]["explicit"], next["steps"]);
}

#[test]
fn failed_step_launch_and_invalid_bindings_keep_values_out_of_errors() {
    let f = pipeline(false, "", "", "exit 0");
    // Keep the fixture wrapper executable so tool discovery cannot fall back.
    f.write("bin/asuite", "#!/nonexistent/fixture-interpreter\n");
    let row = invoke(&f, RUN, "pass", false);
    assert_eq!(row["processOutcome"], "failed");
    assert_eq!(row["steps"][0]["outcome"], "failed");
    assert_eq!(row["steps"][1]["outcome"], "not_started");
    assert!(!f.root().join("calls").exists());
    f.write(
        JOBS,
        &f.read(JOBS)
            .replace("sample/vars#KEY", &format!("bad {SECRET}")),
    );
    f.reject(INSTALL);
}

fn assert_stopped(f: &Fixture, receipt: &Value, outcome: &str) {
    let pids: Vec<u32> = f
        .read("pids")
        .split_whitespace()
        .map(|s| s.parse().unwrap())
        .collect();
    assert_eq!(pids.len(), 2);
    until(|| pids.iter().all(|&pid| stopped(pid)));
    assert_eq!(f.read("launched"), "prepare\nwork\n");
    assert_eq!(receipt["processOutcome"], outcome);
    assert_eq!(receipt["steps"][0]["exitCode"], 0);
    assert_eq!(receipt["steps"][1]["outcome"], outcome);
    assert!(receipt["steps"][1]["exitCode"].is_null());
    assert_eq!(receipt["steps"][2]["outcome"], "not_started");
    assert!(receipt["steps"][2]["startedAt"].is_null());
    assert!(!f.read(RECEIPTS).contains(SECRET));
}

fn sleeping(heavy: bool, job_limit: &str, step_limit: &str, prepare: &str, work: &str) -> Fixture {
    pipeline(
        heavy,
        job_limit,
        &format!("onFailure = \"continue\"\n{step_limit}"),
        &format!(
            r#"case "$1" in
prepare) {prepare} ;;
work)
    trap '' TERM
    /bin/sleep {work} &
    echo "$$ $!" > pids
    : > ready
    wait ;;
esac"#
        ),
    )
}

#[test]
fn step_limit_and_remaining_job_budget_both_stop_the_group_even_with_continue() {
    let f = sleeping(true, "", "timeoutSeconds = 1", ":", "12");
    assert_stopped(&f, &invoke(&f, EXEC, "pass", false), "timed_out");

    // Each step fits in three seconds alone. The second step must only
    // receive what remains after the first has consumed part of the budget.
    let f = sleeping(
        false,
        "timeoutSeconds = 3",
        "timeoutSeconds = 3",
        "/bin/sleep 1.5",
        "2",
    );
    assert_stopped(&f, &invoke(&f, EXEC, "pass", false), "timed_out");
}

#[test]
fn interrupt_stops_an_untimed_step_group_and_never_starts_the_next_step() {
    for heavy in [false, true] {
        let f = sleeping(heavy, "", "", ":", "15");
        let runner = f
            .command(EXEC)
            .env_clear()
            .env("HOME", f.root().join("home"))
            .env("PATH", f.root().join("bin"))
            .spawn()
            .unwrap();
        until(|| f.root().join("ready").exists());
        assert!(
            Command::new("/bin/kill")
                .args(["-TERM", &runner.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
        let out = runner.wait_with_output().unwrap();
        check_redaction(&out);
        assert_eq!(out.status.signal(), Some(15));
        let row = &f.json(RECEIPTS)["explicit"][0];
        assert_stopped(&f, row, "interrupted");
        assert_eq!(row["ledgerRecorded"], false);
    }
}
