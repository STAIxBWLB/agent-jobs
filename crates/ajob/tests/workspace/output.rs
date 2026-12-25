//! What a person sees. Every other module reads `--json`.
use super::*;

/// `ajob` without `--json` and without the caller's color and locale settings.
fn human(f: &Fixture, args: &[&str]) -> Command {
    let mut command = Command::new(AJOB);
    command.arg("--workspace").arg(f.root()).args(args);
    for name in [
        "NO_COLOR",
        "FORCE_COLOR",
        "CLICOLOR",
        "CLICOLOR_FORCE",
        "COLUMNS",
        "LC_ALL",
        "LC_CTYPE",
    ] {
        command.env_remove(name);
    }
    command
        .env("HOME", f.root().canonicalize().unwrap().join("home"))
        .env("LANG", "en_US.UTF-8")
        .env("TERM", "xterm");
    command
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap()
}

#[test]
fn json_bytes_of_status_and_doctor_are_stable() {
    // Written by ajob 0.3.0 for the same fixture.
    const PLAIN: &str = include_str!("status.json");
    const DIAGNOSED: &str = include_str!("status-diagnose.json");
    let f = Fixture::new();
    for command in ["status", "doctor"] {
        for (args, expected) in [
            (&[command, "--json"][..], PLAIN),
            (&[command, "--json", "--diagnose"], DIAGNOSED),
        ] {
            let out = human(&f, args)
                .arg("--color=always")
                .env("FORCE_COLOR", "1")
                .output()
                .unwrap();
            assert!(out.status.success() && out.stderr.is_empty());
            assert_eq!(text(&out.stdout), expected, "{args:?}");
        }
    }
}

#[test]
fn the_report_follows_color_locale_and_width() {
    let f = standalone("/usr/bin/true");
    let run = |args: &[&str], env: &[(&str, &str)]| {
        let out = human(&f, args).envs(env.iter().copied()).output().unwrap();
        assert!(out.stderr.is_empty(), "{}", text(&out.stderr));
        (out.status.code(), text(&out.stdout).to_owned())
    };
    let (status, view) = run(&["status"], &[]);
    let (doctor, check) = run(&["doctor"], &[]);
    assert_eq!((status, doctor), (Some(0), Some(1)));
    assert!(view.contains("ajob Status") && view.contains("explicit: not registered"));
    assert!(view.contains("install --id explicit"), "{view}");
    assert!(!view.contains("1 failed"));
    assert!(check.trim_end().ends_with("1 failed"), "{check}");
    // The calls can fall on both sides of a minute.
    let ages = |view: &str| -> Vec<String> {
        let words = view.split_whitespace().filter(|word| {
            let digits = word.trim_end_matches(['m', 'h', 'd']);
            digits == *word || digits.parse::<u64>().is_err()
        });
        words.map(str::to_owned).collect()
    };
    let diagnosed = run(&["status", "--diagnose"], &[]).1;
    assert_eq!(ages(&diagnosed), ages(&view));

    let colored = |args, env| run(args, env).1.contains('\x1b');
    assert!(!colored(&["doctor"], &[]));
    assert!(colored(&["doctor", "--color=always"], &[("NO_COLOR", "1")]));
    assert!(colored(&["doctor"], &[("FORCE_COLOR", "1")]));
    assert!(!colored(
        &["doctor"],
        &[("FORCE_COLOR", "1"), ("NO_COLOR", "1")]
    ));
    assert!(!colored(
        &["doctor", "--color=never"],
        &[("FORCE_COLOR", "1")]
    ));

    assert!(!view.is_ascii());
    let (_, narrow) = run(&["doctor"], &[("LANG", "C"), ("COLUMNS", "80")]);
    assert!(narrow.is_ascii(), "{narrow}");
    assert!(run(&["doctor", "--ascii"], &[]).1.is_ascii());
    let json = run(&["doctor", "--json"], &[]);
    assert_eq!(run(&["doctor", "--json", "--ascii"], &[]), json);
    let root = f.root().to_str().unwrap();
    for line in narrow.lines() {
        assert!(line.len() <= 80 || line.contains(root), "{line}");
    }
}

#[test]
fn usage_errors_exit_2_and_failures_exit_1() {
    let f = Fixture::new();
    for args in [
        &["nope"][..],
        &["status", "--nope"],
        &["status", "--color=loud"],
        &["next", "sample"],
        &["import"],
        &[],
    ] {
        let out = human(&f, args).output().unwrap();
        let err = text(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {err}");
        assert!(out.stdout.is_empty());
        assert!(err.starts_with("ajob: invalid arguments: "), "{err}");
        assert!(err.contains("\nUsage: ajob "), "{err}");
        assert!(err.contains("\nRun 'ajob help"), "{err}");
    }
    let missing = Command::new(AJOB)
        .args(["--live", "status"])
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(2));
    let err = text(&missing.stderr);
    assert!(err.starts_with("ajob: invalid arguments: specify --workspace\n"));
    assert!(err.contains("\nUsage: ajob status ") && err.contains("'ajob help status'"));

    for args in [&["--help"][..], &["--version"], &["help", "status"]] {
        let out = human(&f, args).output().unwrap();
        assert!(out.status.success() && out.stderr.is_empty(), "{args:?}");
    }

    // clap leaves the usage line out of these errors.
    for (args, topic) in [
        (vec!["next", "demo", "--after", "yesterday"], "next"),
        (vec!["import", "maru", "--color=loud"], "import maru"),
    ] {
        let out = human(&f, &args).output().unwrap();
        let err = text(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{err}");
        assert!(err.contains(&format!("\nUsage: ajob {topic} ")), "{err}");
        assert!(err.contains(&format!("'ajob help {topic}'")), "{err}");
    }
    let f = standalone("/usr/bin/true");
    for (count, code) in [("0", 2), ("1", 0), ("100", 0), ("101", 2)] {
        let args = [
            "next",
            "explicit",
            "--after",
            "1800000000",
            "--count",
            count,
        ];
        let out = human(&f, &args).output().unwrap();
        let err = text(&out.stderr);
        assert_eq!(out.status.code(), Some(code), "{count}: {err}");
    }

    // Only the second one is an instant that the calendar can represent.
    for (after, code) in [("8210266790400", 2), ("8210266790399", 1)] {
        let args = ["next", "explicit", "--count", "100", "--after", after];
        let out = human(&f, &args).env("TZ", "Asia/Seoul").output().unwrap();
        assert_eq!(out.status.code(), Some(code), "{}", text(&out.stderr));
    }

    f.write(SCHEDULER, "broken");
    let out = human(&f, &["doctor"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).starts_with("ajob: doctor: "));
    assert!(out.stdout.is_empty());
}

/// A pipe that nobody reads.
fn closed() -> std::io::PipeWriter {
    std::io::pipe().unwrap().1
}

#[test]
fn output_that_cannot_be_written_is_an_error() {
    let f = standalone("/usr/bin/false");
    f.apply(&["install"]);
    for args in [
        &["status"][..],
        &["doctor"],
        &["status", "--json"],
        &["--help"],
        &["--version"],
        &["help", "next"],
        &["run", "explicit"],
        &["exec", "explicit"],
    ] {
        let out = human(&f, args).stdout(closed()).output().unwrap();
        let err = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {err}");
        assert!(
            err.contains(": cannot write to stdout: "),
            "{args:?}: {err}"
        );
        if args.contains(&"explicit") {
            let row = f.json(RECEIPTS);
            let row = row["explicit"].as_array().unwrap().last().unwrap();
            let id = row["runId"].as_str().unwrap();
            assert!(err.contains(&format!("see receipt {id}\n")), "{err}");
        }
    }
}

#[test]
fn an_error_that_cannot_be_written_keeps_its_exit_code() {
    let f = standalone("/usr/bin/false");
    f.apply(&["install"]);
    for (args, code) in [
        (&["status"][..], 1),
        (&["run", "explicit"], 1),
        (&["run", "missing"], 1),
        (&["--help"], 1),
        (&["nonsense"], 2),
    ] {
        let mut command = human(&f, args);
        let status = command.stdout(closed()).stderr(closed()).status().unwrap();
        assert_eq!(status.code(), Some(code), "{args:?}");
    }
    let mut command = Command::new(AJOB);
    let status = command.arg("status").stderr(closed()).status().unwrap();
    assert_eq!(status.code(), Some(2));
}

#[test]
fn a_drifted_guard_blocks_the_suggested_install() {
    let f = standalone("/usr/bin/true");
    f.apply(&["install"]);
    let jobs = f.read(JOBS);
    let (_, job) = jobs.split_once("[[jobs]]").unwrap();
    let second = job
        .replace("explicit", "second")
        .replace(r#""logs""#, r#""logs2""#);
    f.write(JOBS, &format!("{jobs}[[jobs]]{second}"));
    let shown = |f: &Fixture| {
        let out = human(f, &["status"]).output().unwrap();
        text(&out.stdout).to_owned()
    };
    assert!(shown(&f).contains("install --id second"), "{}", shown(&f));
    let plan = f.call(&["install", "--id", "second"]);
    assert_eq!(plan["selected"], json!(["second"]));
    let mut scheduler = f.json(SCHEDULER);
    for unit in scheduler["units"].as_array_mut().unwrap() {
        if unit["id"] == "guard" {
            unit["contents"] = json!("drift");
        }
    }
    f.put(SCHEDULER, scheduler);
    assert!(!shown(&f).contains("install --id"), "{}", shown(&f));
    let plan = f.call(&["install", "--id", "second"]);
    assert_eq!(plan["selected"], json!([]));
}

#[test]
fn help_fits_eighty_columns() {
    let f = Fixture::new();
    for command in [
        "",
        "install",
        "start",
        "import",
        "import maru",
        "rollback",
        "run",
        "exec",
        "next",
        "tick",
        "status",
        "doctor",
        "manifest",
        "mcp",
    ] {
        for flag in ["-h", "--help"] {
            let args: Vec<_> = command.split_whitespace().chain([flag]).collect();
            let out = human(&f, &args).env("COLUMNS", "80").output().unwrap();
            assert!(out.status.success(), "{args:?}");
            for line in text(&out.stdout).lines() {
                assert!(line.chars().count() <= 80, "{args:?}: {line}");
            }
        }
    }
}

#[test]
fn help_follows_the_color_option() {
    let f = Fixture::new();
    let colored = |args: &[&str], name: &str| {
        let out = human(&f, args).env(name, "1").output().unwrap();
        assert!(out.status.success() && out.stderr.is_empty(), "{args:?}");
        text(&out.stdout).contains('\x1b')
    };
    assert!(colored(&["--color=always", "status", "--help"], "NO_COLOR"));
    let never = ["--color=never", "status", "--help"];
    assert!(!colored(&never, "CLICOLOR_FORCE"));
    assert!(!colored(&["status", "--help"], "NO_COLOR"));
}

#[test]
fn a_suggested_command_with_leading_hyphens_parses() {
    let f = standalone("/usr/bin/true");
    let jobs = fs::read_to_string(f.root().join(JOBS)).unwrap();
    f.write(JOBS, &jobs.replace("\"explicit\"", "\"-daily\""));
    let workspace = f.root().join("-team");
    std::os::unix::fs::symlink(".", &workspace).unwrap();
    let ajob = |args: &[&str]| {
        let mut command = Command::new(AJOB);
        let command = command.current_dir(f.root()).args(args);
        let command = command.arg("--color=never").env("COLUMNS", "200");
        let out = command.output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        text(&out.stdout).to_owned()
    };
    let shown = ajob(&["--workspace=-team", "status"]);
    let step = shown.split_once("ajob --workspace").unwrap().1;
    let step = format!("--workspace{}", step.lines().next().unwrap());
    assert!(step.ends_with("install --id=-daily"), "{shown}");
    let plan = ajob(&step.split(' ').collect::<Vec<_>>());
    assert!(plan.contains("\"applied\": false"), "{plan}");
}

#[test]
fn an_unfinished_change_suggests_the_rollback_preview() {
    let f = standalone("/usr/bin/true");
    f.apply(&["install"]);
    let mut history = f.json(".ajob/recovery.json");
    history[0]["applied"] = json!(false);
    f.put(".ajob/recovery.json", history);
    let out = human(&f, &["status"]).output().unwrap();
    let view = text(&out.stdout);
    assert!(view.contains("workspace: unfinished change"), "{view}");
    assert!(view.contains("--scheduler launchd rollback\n"), "{view}");
}

#[test]
fn a_request_that_started_nothing_is_not_a_failed_run() {
    let f = standalone("/usr/bin/true");
    f.apply(&["install"]);
    let jobs = fs::read_to_string(f.root().join(JOBS)).unwrap();
    f.write(JOBS, &jobs.replace("[[jobs]]", "[[jobs]]\nenabled = false"));
    let out = human(&f, &["run", "explicit"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let receipt: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        text(&out.stderr),
        format!(
            "ajob: explicit: run outcome disabled, see receipt {}\n",
            receipt["runId"].as_str().unwrap()
        )
    );
}

#[test]
fn a_failed_run_names_its_receipt() {
    let f = standalone("/usr/bin/false");
    f.apply(&["install"]);
    let out = human(&f, &["run", "explicit"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let receipt: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        text(&out.stderr),
        format!(
            "ajob: explicit: run failed, see receipt {}\n",
            receipt["runId"].as_str().unwrap()
        )
    );
}
