use super::*;
use std::os::unix::process::ExitStatusExt;
use std::time::{Duration, Instant};

pub(super) fn until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(4);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out awaiting fixture");
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub(super) fn stopped(pid: u32) -> bool {
    let ps = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "stat="])
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&ps.stdout);
    state.trim().is_empty() || state.trim().starts_with('Z')
}

fn interrupt(heavy: bool, signal: &str, number: i32, tick: bool) {
    let f = declared(
        heavy,
        r#"if [ -f ready ]; then exit 0; fi
trap '' TERM
/bin/sleep 15 &
echo "$$ $!" > pids
: > ready
wait"#,
        r#", recoveryMode = "missedFire", recoveryIntervalSeconds = 30"#,
    );
    let mut jobs = f
        .read(JOBS)
        .replace("timeoutSeconds = 1\n", "timeoutSeconds = 12\n");
    if tick {
        let second = jobs[jobs.find("[[jobs]]").unwrap()..].replace("explicit", "second");
        jobs.push_str(&second);
        f.put(".ajob/state.json", json!({"explicit":{}, "second":{}}));
    }
    f.write(JOBS, &jobs);
    f.apply(INSTALL);
    let mut runner = f
        .command(if tick { TICK } else { EXEC })
        .env_clear()
        .env("HOME", f.root().join("home"))
        .env("PATH", f.root().join("bin"))
        .spawn()
        .unwrap();
    until(|| f.root().join("ready").exists());
    let pids: Vec<u32> = f
        .read("pids")
        .split_whitespace()
        .map(|p| p.parse().unwrap())
        .collect();
    assert_eq!(pids.len(), 2);
    // Block publication, not signal delivery or the waiter.
    let lock = ajob_core::Workspace::lock(f.root()).unwrap();
    assert!(
        Command::new("/bin/kill")
            .args(["-s", signal, &runner.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    until(|| pids.iter().all(|pid| stopped(*pid)));
    assert!(runner.try_wait().unwrap().is_none());
    drop(lock);
    assert_eq!(runner.wait().unwrap().signal(), Some(number));
    let ledger = f.json(RECEIPTS);
    assert!(ledger.get("second").is_none());
    let row = &ledger["explicit"][0];
    assert_eq!(row["processOutcome"], "interrupted");
    assert!(row["finishedAt"].is_null() && row["exitCode"].is_null());
    assert_eq!(row["ledgerRecorded"], false);
    assert_eq!(row["child"]["pid"], pids[0]);
    assert!(!row["child"]["start"].as_str().unwrap().is_empty());
    let held = invoke(&f, EXEC, "pass", false);
    assert_eq!(held["processOutcome"], "interrupted");
    assert_eq!(held["coalescedInto"], row["runId"]);
    assert_eq!(invoke(&f, RUN, "pass", true)["exitCode"], 0);
    assert_eq!(f.read("calls").matches("payload").count(), 2);
}

#[test]
fn runner_signals_interrupt_the_timed_group_and_hold_the_fire() {
    for heavy in [false, true] {
        for (signal, number) in [("TERM", 15), ("INT", 2), ("HUP", 1)] {
            interrupt(heavy, signal, number, false);
        }
    }
}

#[test]
fn interrupted_tick_never_admits_the_second_due_job() {
    interrupt(false, "TERM", 15, true);
}

#[test]
fn a_stopped_tick_keeps_the_storage_error_of_an_earlier_job() {
    // The first job drops its own receipt once its start is stored.
    let f = declared(
        false,
        r#"if [ ! -f first ]; then
: > first
until /usr/bin/grep -q '"running"' .ajob/receipts.json; do /bin/sleep 0.01; done
echo '{}' > .ajob/receipts.json
exit 0
fi
: > ready
exec /bin/sleep 15"#,
        r#", recoveryMode = "missedFire", recoveryIntervalSeconds = 30"#,
    );
    let jobs = f
        .read(JOBS)
        .replace("timeoutSeconds = 1\n", "timeoutSeconds = 12\n");
    let second = jobs[jobs.find("[[jobs]]").unwrap()..].replace("explicit", "second");
    f.write(JOBS, &(jobs + &second));
    f.put(".ajob/state.json", json!({"explicit":{}, "second":{}}));
    f.apply(INSTALL);
    let runner = f
        .command(TICK)
        .env_clear()
        .env("HOME", f.root().join("home"))
        .env("PATH", f.root().join("bin"))
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    until(|| f.root().join("ready").exists());
    // SAFETY: the runner is an unreaped child of this process.
    unsafe { libc::kill(runner.id() as i32, libc::SIGTERM) };
    let out = runner.wait_with_output().unwrap();
    assert_eq!(out.status.signal(), Some(15));
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        error.contains("ajob: explicit: the result may not be fully stored, see receipt "),
        "{error}"
    );
    let ledger = f.json(RECEIPTS);
    assert!(ledger.get("explicit").is_none());
    assert_eq!(ledger["second"][0]["processOutcome"], "interrupted");
}

#[test]
fn inherited_ignored_hup_stays_ignored_in_runner_and_child() {
    let f = fixture(
        false,
        r#"kill -HUP "$PPID"
kill -HUP "$$"
exit 0"#,
    );
    let out = Command::new("/bin/sh")
        .args([
            "-c",
            "trap '' HUP; exec \"$@\"",
            "fixture",
            AJOB,
            "--workspace",
        ])
        .arg(f.root())
        .args(EXEC)
        .env_clear()
        .env("HOME", f.root().join("home"))
        .env("PATH", f.root().join("bin"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", out.status);
    assert_eq!(output(out)["exitCode"], 0);
}

#[test]
fn payload_signalling_the_runner_then_exiting_keeps_the_interruption() {
    let f = fixture(false, r#"kill -TERM "$PPID"; exit 0"#);
    let out = invoke_output(&f, EXEC, "pass", false);
    assert_eq!(out.status.signal(), Some(15));
    let row = &f.json(RECEIPTS)["explicit"][0];
    assert_eq!(row["processOutcome"], "interrupted");
    assert!(row["child"]["pid"].is_number());
    assert!(row["finishedAt"].is_null() && row["exitCode"].is_null());
    assert_eq!(row["ledgerRecorded"], false);
}

#[test]
fn a_launcher_that_blocks_the_signals_does_not_hide_an_interruption() {
    use std::os::unix::process::CommandExt;
    for (signal, number) in [("TERM", 15), ("INT", 2), ("HUP", 1)] {
        let f = fixture(false, &format!(r#"kill -{signal} "$PPID"; exit 0"#));
        let mut runner = f.command(EXEC);
        runner
            .env_clear()
            .env("HOME", f.root().join("home"))
            .env("PATH", f.root().join("bin"));
        // SAFETY: both calls are async-signal-safe and use owned storage.
        unsafe {
            runner.pre_exec(|| {
                let mut set = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                    libc::sigaddset(&mut set, sig);
                }
                libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
                Ok(())
            });
        }
        let out = runner.output().unwrap();
        assert_eq!(out.status.signal(), Some(number), "{signal}");
        let row = &f.json(RECEIPTS)["explicit"][0];
        assert_eq!(row["processOutcome"], "interrupted", "{signal}");
        assert!(row["finishedAt"].is_null() && row["exitCode"].is_null());
    }
}

#[test]
fn signal_and_exit_while_the_runner_is_stopped_are_an_interruption() {
    let f = fixture(
        false,
        r#"echo $$ > pid
kill -STOP "$PPID"
kill -TERM "$PPID"
exit 0"#,
    );
    let mut runner = f
        .command(EXEC)
        .env_clear()
        .env("HOME", f.root().join("home"))
        .env("PATH", f.root().join("bin"))
        .spawn()
        .unwrap();
    // The stopped runner cannot reap the payload. It meets the signal and the
    // exit together when it continues.
    until(|| f.root().join("pid").exists() && !f.read("pid").is_empty());
    let pid = f.read("pid").trim().parse().unwrap();
    until(|| stopped(pid));
    assert!(
        Command::new("/bin/kill")
            .args(["-CONT", &runner.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(runner.wait().unwrap().signal(), Some(15));
    let row = &f.json(RECEIPTS)["explicit"][0];
    assert_eq!(row["processOutcome"], "interrupted");
    assert!(row["finishedAt"].is_null() && row["exitCode"].is_null());
}

#[test]
fn a_parent_that_ignores_sigchld_does_not_change_the_outcome() {
    // An untimed program has its own wait and no other signal handling.
    for timed in [true, false] {
        let f = declared(false, "exit 19", "");
        if !timed {
            f.write(JOBS, &f.read(JOBS).replace("timeoutSeconds = 1\n", ""));
        }
        f.apply(INSTALL);
        sigchld_ignored(&f);
    }
}

fn sigchld_ignored(f: &Fixture) {
    let out = Command::new("/usr/bin/python3")
        .args([
            "-c",
            "import os,signal,sys; signal.signal(signal.SIGCHLD, signal.SIG_IGN); os.execv(sys.argv[1], sys.argv[1:])",
            AJOB,
            "--workspace",
        ])
        .arg(f.root())
        .args(EXEC)
        .env_clear()
        .env("HOME", f.root().join("home"))
        .env("PATH", f.root().join("bin"))
        .output()
        .unwrap();
    let row = output(out);
    assert_eq!(row["processOutcome"], "exited");
    assert_eq!(row["exitCode"], 19);
}

#[test]
fn signal_while_publishing_does_not_replace_an_observed_exit() {
    let f = declared(
        false,
        r#"echo $$ > pid
: > ready
while [ ! -f finish ]; do /bin/sleep 0.02; done
exit 19"#,
        "",
    );
    f.write(
        JOBS,
        &f.read(JOBS)
            .replace("timeoutSeconds = 1", "timeoutSeconds = 12"),
    );
    f.apply(INSTALL);
    let mut runner = f
        .command(EXEC)
        .env_clear()
        .env("HOME", f.root().join("home"))
        .env("PATH", f.root().join("bin"))
        .spawn()
        .unwrap();
    until(|| f.root().join("ready").exists());
    let lock = ajob_core::Workspace::lock(f.root()).unwrap();
    f.write("finish", "");
    // Wait for reaping, not just a zombie. Publication is still blocked.
    until(|| {
        !Command::new("/bin/kill")
            .args(["-0", f.read("pid").trim()])
            .output()
            .unwrap()
            .status
            .success()
    });
    assert!(
        Command::new("/bin/kill")
            .args(["-TERM", &runner.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    drop(lock);
    assert_eq!(runner.wait().unwrap().signal(), Some(15));
    let row = &f.json(RECEIPTS)["explicit"][0];
    assert_eq!(row["processOutcome"], "exited");
    assert_eq!(row["exitCode"], 19);
    assert_eq!(row["ledgerRecorded"], true);
}

#[test]
fn a_stopped_run_names_the_receipt_it_could_not_store() {
    // The signal ends the runner before it can return the error.
    let f = fixture(
        false,
        r#"until case "$(cat .ajob/receipts.json)" in *running*) ;; *) false ;; esac
do :; done
mv .ajob/receipts.json stored
mkdir .ajob/receipts.json
kill -TERM "$PPID""#,
    );
    let out = f
        .command(EXEC)
        .env_clear()
        .env("HOME", f.root().join("home"))
        .env("PATH", format!("{}:/bin", f.root().join("bin").display()))
        .output()
        .unwrap();
    check_redaction(&out);
    let error = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.signal(), Some(libc::SIGTERM), "{error}");
    let id = f.json("stored")["explicit"][0]["runId"].clone();
    let expected = format!("see receipt {}: ", id.as_str().unwrap());
    assert!(error.starts_with("ajob: explicit: ") && error.lines().count() == 1);
    assert!(error.contains(&expected), "{error}");
    assert!(error.contains("receipts.json"), "{error}");
}
