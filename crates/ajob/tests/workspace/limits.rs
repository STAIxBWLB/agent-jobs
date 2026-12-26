use super::*;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

const INSTALL: &[&str] = &["--scheduler", "systemd", "install"];
const EXEC: &[&str] = &["--scheduler", "systemd", "exec", "explicit"];
const RUN: &[&str] = &["--scheduler", "systemd", "run", "explicit"];
const TICK: &[&str] = &["--scheduler", "systemd", "tick"];

// dot's admitted command gets a process group of its own. Forward stdin
// unchanged and keep the wrapper's JSON streams separate from the payload.
const DOT: &str = r#"#!/usr/bin/python3
import hashlib, json, os, signal, subprocess, sys, time
assert sys.argv[1:6] == ["admit","--json","--wait","0s","--"]
assert "TOKEN" not in os.environ
with open("calls","a") as f:
    f.write("admit\n")
mode = os.environ.get("STUB_MODE")
stdin = None
def prove(error, stored):
    # Stand in for the supervisor, which alone uses the ticket. Then hand the
    # ticket on.
    global stdin
    ticket = os.read(0, 32)
    stdin, end = os.pipe()
    os.write(end, ticket)
    os.close(end)
    text = json.dumps(["fault", list(ticket), error, stored], separators=(",", ":"))
    return hashlib.sha256(text.encode()).hexdigest()
def forge(stored):
    # The wrapper can read the ledger, but it has no proof.
    with open(".ajob/receipts.json") as f:
        run = json.load(f)["explicit"][-1]["runId"]
    line = {"run_id":run,"proof":run,"error":"forged fault","stored":stored}
    print(json.dumps(line), flush=True)
if mode in ("defer-unstored", "broken-unstored"):
    os.remove(".ajob/state.json")
    os.mkdir(".ajob/state.json")
    mode = mode.split("-")[0]
if mode == "defer":
    print(json.dumps({"outcome":"deferred","reason":"fixture-secret-do-not-log"}))
    sys.exit(75)
if mode == "broken":
    print("fixture-secret-do-not-log", file=sys.stderr)
    sys.exit(75)
if mode == "edit":
    from pathlib import Path
    path = Path(".ajob/jobs.toml")
    path.write_text(path.read_text().replace("Synthetic limited job", "Changed"))
if mode == "drift":
    from pathlib import Path
    path = Path(".ajob/scheduler.json")
    data = json.loads(path.read_text())
    data["units"][0]["active"] = False
    path.write_text(json.dumps(data))
if mode == "sealed":
    forge(False)
    forge(True)
    # The supervisor can replace the ledger but cannot sync its directory.
    os.chmod(".ajob", 0o300)
if mode in ("forged", "forged-unstored"):
    forge(mode == "forged")
    sys.exit(1)
if mode == "faulted-large":
    # What the supervisor prints when it cannot take over.
    error = "synthetic\nfault" + " and more" * 500000
    print(json.dumps({"proof":prove(error, False),"error":error,"stored":False}))
    sys.exit(1)
if mode == "faulted":
    proof = prove("synthetic\nfault", True)
if mode == "slow":
    time.sleep(1.2)
child = subprocess.Popen(sys.argv[6:], stdin=stdin, preexec_fn=os.setpgrp)
for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
    if signal.getsignal(sig) != signal.SIG_IGN:
        signal.signal(sig, lambda sig, frame: os.killpg(child.pid, sig))
rc = child.wait()
if mode == "faulted":
    # What the supervisor prints when only an earlier write failed.
    print(json.dumps({"proof":proof,"error":"synthetic\nfault","stored":True}))
if mode == "ran-forged":
    forge(False)
print(json.dumps({"outcome":"completed","exit_code":rc}), file=sys.stderr)
sys.exit(rc)
"#;

const ASUITE: &str = r#"#!/bin/sh
set -eu
[ "$1" = secrets ] && [ "$2" = exec ] && [ "$3" = --env ] &&
[ "$4" = "OTHER=sample/value" ] && [ "$5" = --env ] &&
[ "$6" = "TOKEN=sample/vars#KEY" ] && [ "$7" = -- ] || exit 91
shift 7
echo secrets >> calls
export TOKEN=fixture-secret-do-not-log
exec "$@"
"#;

fn fixture(heavy: bool, body: &str) -> Fixture {
    configured(
        heavy,
        body,
        r#", recoveryMode = "missedFire", recoveryIntervalSeconds = 30"#,
    )
}

fn declared(heavy: bool, body: &str, recovery: &str) -> Fixture {
    let f = standalone("payload");
    fs::create_dir(f.root().join("bin")).unwrap();
    let script = format!(
        "#!/bin/sh\nset -eu\n[ \"$TOKEN\" = {SECRET} ] || exit 93\necho payload >> calls\n{body}\n"
    );
    for (path, text) in [
        ("bin/dot", DOT),
        ("bin/asuite", ASUITE),
        ("payload", &script),
    ] {
        f.write(path, text);
        fs::set_permissions(f.root().join(path), fs::Permissions::from_mode(0o700)).unwrap();
    }
    f.write(JOBS,&format!(r#"schema = 2
[[jobs]]
id = "explicit"
title = "Synthetic limited job"
heavy = {heavy}
timeoutSeconds = 1
program = {{ command = "payload", secretEnv = {{ TOKEN = "sample/vars#KEY", OTHER = "sample/value" }} }}
schedule = {{ cron = "0 0 * * *", timeZone = "UTC"{recovery} }}
logs = {{ dir = "logs" }}
"#));
    f.put(".ajob/state.json", json!({"explicit":{}}));
    f
}

fn configured(heavy: bool, body: &str, recovery: &str) -> Fixture {
    let f = declared(heavy, body, recovery);
    let plan = f.apply(INSTALL);
    assert_eq!(plan["selected"], json!(["explicit"]));
    assert_eq!(
        plan["environment_keys"]["explicit"],
        json!(["OTHER", "TOKEN"])
    );
    assert!(!plan.to_string().contains("sample/vars"));
    assert!(!f.root().join("calls").exists());
    f
}

fn invoke(f: &Fixture, args: &[&str], mode: &str, success: bool) -> Value {
    output(invoke_output(f, args, mode, success))
}

fn deferred(f: &Fixture, args: &[&str]) -> Value {
    let out = invoke_output(f, args, "defer", false);
    assert_eq!(out.status.code(), Some(1));
    let message = String::from_utf8_lossy(&out.stderr);
    assert!(
        message.contains("deferred") && !message.contains("failed"),
        "{message}"
    );
    assert_eq!(
        message.contains("will not be retried automatically"),
        args != RUN
    );
    assert_eq!(message.contains("manually"), args != RUN);
    output(out)
}

fn invoke_output(f: &Fixture, args: &[&str], mode: &str, success: bool) -> Output {
    let out = f
        .command(args)
        .env_clear()
        .env("HOME", f.root().join("home"))
        .env("PATH", f.root().join("bin"))
        .env("STUB_MODE", mode)
        .output()
        .unwrap();
    check_redaction(&out);
    assert_eq!(
        out.status.success(),
        success,
        "{args:?} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    for file in [
        SCHEDULER,
        ".ajob/recovery.json",
        RECEIPTS,
        ".ajob/state.json",
    ] {
        assert!(!f.read(file).contains(SECRET), "{file}");
    }
    out
}

fn admission_failure(f: &Fixture, args: &[&str], mode: &str) {
    let out = invoke_output(f, args, mode, false);
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        error.contains("Payload not started")
            && error.contains("dot is installed")
            && error.contains("PATH")
            && error.contains("scheduler")
            && error.contains("dot admit status"),
        "{error}"
    );
    let value = output(out);
    let row = if args == TICK { &value[0] } else { &value };
    assert_eq!(row["processOutcome"], "failed");
    assert!(row["child"].is_null() && row["startedAt"].is_null());
    assert!(row.get("guidance").is_none());
    assert_eq!(row, &f.json(RECEIPTS)["explicit"][0]);
}

#[test]
fn deferred_fire_skips_secrets_payload_and_later_recovery() {
    let f = fixture(true, "exit 0");
    let rows = deferred(&f, TICK);
    let row = &rows[0];
    assert_eq!(row["processOutcome"], "deferred");
    assert_eq!(row["exitCode"], 75);
    assert_eq!(row["ledgerRecorded"], true);
    assert!(row["child"].is_null() && row["startedAt"].is_null());
    assert!(!f.root().join("logs").exists());
    let mut state = f.json(".ajob/state.json");
    assert!(state["explicit"]["lastSuccessAt"].is_null());
    state["explicit"]["lastRunAt"] = json!(1);
    f.put(".ajob/state.json", state);
    assert_eq!(invoke(&f, TICK, "pass", true), json!([]));
    assert_eq!(
        invoke(&f, EXEC, "pass", false)["processOutcome"],
        "deduplicated"
    );
    assert_eq!(f.read("calls"), "admit\n");
}

#[test]
fn payload_exit_75_is_an_exit_and_bad_wrapper_output_is_a_failure() {
    let f = fixture(true, "exit 75");
    let out = invoke_output(&f, EXEC, "pass", false);
    assert!(!String::from_utf8_lossy(&out.stderr).contains("deferred"));
    let row = output(out);
    assert_eq!(row["processOutcome"], "exited");
    assert_eq!(row["exitCode"], 75);
    assert!(row["startedAt"].is_number());
    assert_eq!(f.read("calls"), "admit\nsecrets\npayload\n");
    assert_eq!(f.json(RECEIPTS)["explicit"][0], row);
    let f = fixture(true, "exit 0");
    admission_failure(&f, EXEC, "broken");
    assert_eq!(f.read("calls"), "admit\n");
}

#[test]
fn unavailable_dot_reports_scheduler_path_guidance_before_launch() {
    for args in [RUN, TICK] {
        let f = fixture(true, "exit 0");
        // A missing interpreter forces ENOENT without invoking a host fallback.
        f.write("bin/dot", "#!/nonexistent/fixture-interpreter\n");
        admission_failure(&f, args, "pass");
        assert!(!f.root().join("calls").exists());
    }
}

#[test]
fn manual_deferral_preserves_the_previous_automatic_fire_and_leaves_the_current_one_due() {
    let f = fixture(true, "exit 0");
    f.put(
        ".ajob/state.json",
        json!({"explicit":{"lastDeferredFireAt":1}}),
    );
    let manual = deferred(&f, RUN);
    assert_eq!(manual["processOutcome"], "deferred");
    assert_eq!(
        f.json(".ajob/state.json")["explicit"]["lastDeferredFireAt"],
        1
    );
    let automatic = invoke(&f, EXEC, "pass", true);
    assert_eq!(automatic["scheduledFireAt"], manual["scheduledFireAt"]);
    assert_eq!(automatic["source"], "calendar");
    assert_eq!(automatic["exitCode"], 0);
    assert_eq!(f.read("calls"), "admit\nadmit\nsecrets\npayload\n");
}

#[test]
fn job_path_cannot_supply_the_secret_wrapper() {
    for heavy in [false, true] {
        let f = declared(heavy, r#"[ "$PATH" = "$HOME/job-bin" ]"#, "");
        fs::create_dir(f.root().join("home/job-bin")).unwrap();
        let fake = "home/job-bin/asuite";
        f.write(fake, "#!/bin/sh\necho wrong-wrapper >> calls\nexit 92\n");
        fs::set_permissions(f.root().join(fake), fs::Permissions::from_mode(0o700)).unwrap();
        f.write(
            JOBS,
            &f.read(JOBS).replace(
                "secretEnv =",
                r#"env = { PATH = "~/job-bin" }, secretEnv ="#,
            ),
        );
        f.apply(INSTALL);

        let row = invoke(&f, RUN, "pass", true);
        assert_eq!(row["exitCode"], 0);
        let calls = if heavy { "admit\n" } else { "" };
        assert_eq!(f.read("calls"), format!("{calls}secrets\npayload\n"));

        f.write("bin/asuite", "#!/nonexistent/fixture-interpreter\n");
        let missing = invoke(&f, RUN, "pass", false);
        assert_eq!(missing["processOutcome"], "failed");
        assert!(missing["child"].is_null() && missing["startedAt"].is_null());
        assert_eq!(f.read("calls"), format!("{calls}secrets\npayload\n{calls}"));
    }
}

#[test]
fn admission_wait_is_outside_timeout_and_private_output_stays_in_logs() {
    let f = fixture(true, "echo \"$TOKEN\"; echo \"$TOKEN\" >&2");
    let row = invoke(&f, EXEC, "slow", true);
    assert_eq!(row["exitCode"], 0);
    assert!(row["startedAt"].as_u64().unwrap() > row["admittedAt"].as_u64().unwrap());
    assert_eq!(f.read("calls"), "admit\nsecrets\npayload\n");
    for log in ["logs/stdout.log", "logs/stderr.log"] {
        assert_eq!(f.read(log).trim(), SECRET);
    }
    f.call(&["--scheduler", "systemd", "status"]);
}

#[test]
fn timeout_reaps_payload_and_stops_term_ignoring_grandchild() {
    for heavy in [false, true] {
        let f = fixture(
            heavy,
            r#"trap '' TERM
echo $$ > parent.pid
/bin/sleep 12 &
echo $! > grandchild.pid
wait"#,
        );
        let row = invoke(&f, EXEC, "pass", false);
        assert_eq!(row["processOutcome"], "timed_out");
        assert!(row["exitCode"].is_null() && row["finishedAt"].is_number());
        assert_eq!(row["ledgerRecorded"], true);
        assert_eq!(f.json(RECEIPTS)["explicit"][0], row);
        assert_eq!(
            f.read("calls"),
            if heavy {
                "admit\nsecrets\npayload\n"
            } else {
                "secrets\npayload\n"
            }
        );
        for file in ["parent.pid", "grandchild.pid"] {
            let pid = f.read(file).trim().parse::<u32>().unwrap();
            let ps = Command::new("ps")
                .args(["-p", &pid.to_string(), "-o", "stat="])
                .output()
                .unwrap();
            let status = String::from_utf8_lossy(&ps.stdout);
            assert!(
                status.trim().is_empty() || status.trim().starts_with('Z'),
                "{file} {status}"
            );
        }
    }
}

#[test]
fn invalid_secret_bindings_or_timeout_fail_before_writes() {
    let f = standalone("/usr/bin/true");
    let original = f.read(JOBS);
    for binding in [
        "TOKEN = 'bad id'",
        "TOKEN = 'sample/vars#'",
        "'1bad' = 'sample'",
        "TOKEN = '../bad'",
    ] {
        f.write(
            JOBS,
            &original.replace(
                "command =",
                &format!("secretEnv = {{ {binding} }}, command ="),
            ),
        );
        let before = f.durable();
        f.reject(INSTALL);
        assert_eq!(before, f.durable());
    }
    f.write(
        JOBS,
        &original.replace("[[jobs]]", "[[jobs]]\ntimeoutSeconds = 0"),
    );
    f.reject(INSTALL);
}

#[test]
fn changed_admission_never_resolves_secrets_or_executes() {
    for mode in ["edit", "drift"] {
        let f = fixture(true, "exit 0");
        admission_failure(&f, EXEC, mode);
        assert_eq!(f.read("calls"), "admit\n");
    }
}

#[test]
fn calendar_deferral_is_not_retried_by_a_second_automatic_request() {
    let f = configured(true, "exit 0", "");
    assert_eq!(deferred(&f, EXEC)["processOutcome"], "deferred");
    assert_eq!(
        invoke(&f, EXEC, "pass", false)["processOutcome"],
        "deduplicated"
    );
    assert_eq!(f.read("calls"), "admit\n");
}

#[test]
fn minimal_path_uses_home_tools_and_warns_only_for_missing_scheduler_tools() {
    let f = declared(true, "exit 0", "");
    let minimal = |args: &[&str]| {
        let out = f
            .command(args)
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", out.status);
        output(out)
    };
    let initial = minimal(INSTALL);
    // Interactive PATH contains both stubs, but scheduler warnings ignore it.
    let interactive = f
        .command(INSTALL)
        .env("PATH", f.root().join("bin"))
        .output()
        .unwrap();
    assert_eq!(output(interactive), initial);
    let warnings = &initial["warnings"]["explicit"];
    for tool in ["dot", "asuite"] {
        let installed = ["/usr/bin", "/bin", "/opt/homebrew/bin", "/usr/local/bin"]
            .iter()
            .any(|dir| {
                fs::metadata(Path::new(dir).join(tool))
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            });
        assert_eq!(warnings.to_string().contains(tool), !installed);
    }
    assert!(!f.root().join("calls").exists());
    fs::create_dir(f.root().join("home/.local")).unwrap();
    fs::rename(f.root().join("bin"), f.root().join("home/.local/bin")).unwrap();
    let preview = minimal(INSTALL);
    assert!(preview.get("warnings").is_none());
    assert_eq!(initial["units"], preview["units"]);
    let fp = preview["fingerprint"].as_str().unwrap();
    assert_eq!(
        minimal(&[INSTALL, &["--confirm", fp]].concat())["applied"],
        true
    );
    assert_eq!(minimal(EXEC)["exitCode"], 0);
    assert_eq!(f.read("calls"), "admit\nsecrets\npayload\n");
}

#[test]
fn a_run_names_the_write_that_failed_also_through_admission() {
    // In the last two the launcher stores the result, not a supervisor.
    for (heavy, mode) in [
        (false, "pass"),
        (true, "pass"),
        (true, "defer-unstored"),
        (true, "broken-unstored"),
    ] {
        let body = match mode {
            "pass" => "rm .ajob/state.json; mkdir .ajob/state.json",
            _ => "exit 0",
        };
        let f = fixture(heavy, body);
        let out = f
            .command(RUN)
            .env_clear()
            .env("HOME", f.root().join("home"))
            .env("PATH", format!("{}:/bin", f.root().join("bin").display()))
            .env("STUB_MODE", mode)
            .output()
            .unwrap();
        check_redaction(&out);
        let error = String::from_utf8_lossy(&out.stderr);
        let id = f.json(RECEIPTS)["explicit"][0]["runId"].clone();
        let id = id.as_str().unwrap();
        assert!(!out.status.success(), "heavy {heavy} {mode}: {error}");
        for part in [
            &format!("may not be fully stored, see receipt {id}: ")[..],
            "state.json",
        ] {
            assert!(error.contains(part), "heavy {heavy} {mode}: {error}");
        }
        assert_eq!(
            error.matches(id).count(),
            1,
            "heavy {heavy} {mode}: {error}"
        );
    }
}

#[test]
fn a_failed_write_during_the_run_keeps_the_stored_result() {
    // Only the supervisor's line reaches the caller. A line of the wrapper
    // changes nothing, whatever the exit of the payload.
    for (body, mode, code) in [
        ("exit 0", "faulted", 0),
        ("exit 7", "faulted", 1),
        ("exit 0", "ran-forged", 0),
        ("exit 1", "ran-forged", 1),
        ("exit 75", "ran-forged", 1),
        ("exit 130", "ran-forged", 1),
        ("kill -KILL $$", "ran-forged", 1),
    ] {
        let f = fixture(true, body);
        let out = invoke_output(&f, RUN, mode, code == 0);
        assert_eq!(out.status.code(), Some(code));
        let error = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(
            error.contains("ajob: explicit: synthetic fault\n"),
            mode == "faulted",
            "{body}: {error}"
        );
        assert!(!error.contains("forged"), "{body}: {error}");
        let printed: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(printed, f.json(RECEIPTS)["explicit"][0]);
        assert!(printed["finishedAt"].is_number() && printed["ledgerRecorded"] == true);
        assert_eq!(f.read("calls").matches("payload").count(), 1);
    }
}

#[test]
fn a_fault_of_a_run_that_stays_on_hold_reaches_the_caller() {
    // The supervisor stores the hold and reports why, as it does when it
    // cannot stop the payload.
    let f = fixture(true, r#"kill -TERM "$PPID"; exec sleep 5"#);
    let out = invoke_output(&f, RUN, "faulted", false);
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        error.contains("ajob: explicit: synthetic fault\n"),
        "{error}"
    );
    let row = &f.json(RECEIPTS)["explicit"][0];
    assert_eq!(row["processOutcome"], "interrupted");
    assert!(row["finishedAt"].is_null());
    let run = row["runId"].as_str().unwrap();
    assert!(error.contains(&format!("see receipt {run}")), "{error}");
}

#[test]
fn a_failed_takeover_names_its_cause_and_the_receipt() {
    let f = fixture(true, "exit 0");
    let sealed = f.root().join("sealed");
    fs::create_dir(&sealed).unwrap();
    fs::set_permissions(&sealed, fs::Permissions::from_mode(0o300)).unwrap();
    let opens = fs::File::open(&sealed).is_ok();
    fs::remove_dir(&sealed).unwrap();
    if opens {
        eprintln!("skipped: this user can open a directory without read permission");
        return;
    }
    let out = f
        .command(RUN)
        .env_clear()
        .env("HOME", f.root().join("home"))
        .env("PATH", f.root().join("bin"))
        .env("STUB_MODE", "sealed")
        .output()
        .unwrap();
    let dir = f.root().join(".ajob");
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    let row = &f.json(RECEIPTS)["explicit"][0];
    let receipt = format!("see receipt {}: ", row["runId"].as_str().unwrap());
    assert!(!out.status.success() && out.stdout.is_empty(), "{error}");
    for part in ["cannot take over", &receipt, "ermission denied"] {
        assert!(error.contains(part), "{error}");
    }
    // The wrapper printed its own lines first.
    assert!(!error.contains("forged"), "{error}");
    assert!(row["startedAt"].is_null() && row["finishedAt"].is_null());
    assert_eq!(f.read("calls"), "admit\n");
}

#[test]
fn a_forged_fault_without_a_supervisor_leaves_no_open_admission() {
    for mode in ["forged", "forged-unstored"] {
        let f = fixture(true, "exit 0");
        let out = invoke_output(&f, RUN, mode, false);
        let error = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(!error.contains("forged"), "{mode}: {error}");
        assert!(error.contains("Payload not started"), "{mode}: {error}");
        let row = output(out);
        assert_eq!(row["processOutcome"], "failed");
        assert_eq!(row["ledgerRecorded"], true);
        assert!(row["finishedAt"].is_number() && row["startedAt"].is_null());
        assert_eq!(row, f.json(RECEIPTS)["explicit"][0]);
        assert_eq!(invoke(&f, RUN, "pass", true)["exitCode"], 0);
        assert_eq!(f.read("calls").matches("payload").count(), 1);
    }
}

#[test]
fn a_caller_that_does_not_read_stderr_blocks_nobody() {
    let f = fixture(true, "exit 0");
    let start = |mode: &str| {
        f.command(RUN)
            .env_clear()
            .env("HOME", f.root().join("home"))
            .env("PATH", f.root().join("bin"))
            .env("STUB_MODE", mode)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let mut child = start("faulted-large");
    // The diagnostic is larger than any default pipe (1 MiB with 64 KiB pages),
    // so the launcher waits for a reader.
    let deadline = Instant::now() + Duration::from_secs(20);
    let finished = || {
        let ledger = fs::read(f.root().join(RECEIPTS)).ok()?;
        let ledger: Value = serde_json::from_slice(&ledger).ok()?;
        ledger["explicit"][0]["finishedAt"].as_i64()
    };
    while finished().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let settled = finished().is_some();
    let free = settled && {
        assert!(child.try_wait().unwrap().is_none());
        let mut next = start("pass");
        while next.try_wait().unwrap().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let done = next.try_wait().unwrap();
        if done.is_none() {
            next.kill().unwrap();
            next.wait().unwrap();
        }
        done.is_some_and(|status| status.success())
    };
    let out = child.wait_with_output().unwrap();
    assert!(settled && free, "the launcher held the workspace");
    assert!(String::from_utf8_lossy(&out.stderr).contains("synthetic fault and more"));
    assert_eq!(output(out)["processOutcome"], "failed");
}

#[path = "termination.rs"]
mod termination;

#[path = "step_limits.rs"]
mod step_limits;
