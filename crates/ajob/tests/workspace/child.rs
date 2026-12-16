use super::*;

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
        job.program.as_mut().unwrap().env.extend([
            ("PATHS".into(), "~:~/bin::~//tools:/bin".into()),
            (
                "LITERAL".into(),
                "12:30:https://example.test/path:~user".into(),
            ),
            ("WORKSPACE_CONFIG".into(), "declared".into()),
        ]);
        job.program.as_mut().unwrap().args = [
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
    jobs.jobs[0].program.as_mut().unwrap().args =
        vec!["-c".into(), "echo out-$TOKEN; echo err-$TOKEN >&2".into()];
    jobs.jobs[0]
        .program
        .as_mut()
        .unwrap()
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

#[cfg(unix)]
#[test]
fn signal_exit_keeps_receipt_code_null_and_records_failure_in_state() {
    let f = standalone("/bin/sh");
    let mut jobs: ajob_core::Jobs = toml::from_str(&f.read(JOBS)).unwrap();
    jobs.jobs[0].program.as_mut().unwrap().args = vec!["-c".into(), "kill -KILL $$".into()];
    f.write(JOBS, &toml::to_string(&jobs).unwrap());
    f.put(
        ".ajob/state.json",
        json!({"explicit":{"lastExitCode":23,"lastSuccessAt":10}}),
    );
    f.apply(&["install"]);
    let out = f.command(&["run", "explicit"]).output().unwrap();
    assert!(!out.status.success());
    let row = output(out);
    assert_eq!(row["processOutcome"], "exited");
    assert!(row["exitCode"].is_null());
    assert_eq!(row["ledgerRecorded"], true);
    assert_eq!(row, f.json(RECEIPTS)["explicit"][0]);
    let state = &f.json(".ajob/state.json")["explicit"];
    assert_eq!(state["lastExitCode"], -1);
    assert_eq!(state["lastSuccessAt"], 10);
}
