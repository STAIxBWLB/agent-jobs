//! What a person sees. Every other module reads `--json`.
use super::*;
use staix_cli_output::cell_width;

/// `ajob` without `--json` and without the caller's color and locale settings.
fn human(f: &Fixture, args: &[&str]) -> Command {
    human_at(f, f.root(), args)
}

fn human_at(f: &Fixture, workspace: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(AJOB);
    command.arg("--workspace").arg(workspace).args(args);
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
    // Neither the markers nor the width depend on how the path is spelled.
    let root = f.root().join("작업");
    std::os::unix::fs::symlink(".", &root).unwrap();
    let run = |args: &[&str], env: &[(&str, &str)]| {
        let mut command = human_at(&f, &root, args);
        let out = command.envs(env.iter().copied()).output().unwrap();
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

    let glyphs = |view: &str| {
        // The path is the caller's and can hold any character. Its wrapped
        // lines have more indentation than any marker.
        ["▸ ", "  ✗ ", "    → "].map(|glyph| view.lines().any(|l| l.starts_with(glyph)))
    };
    assert_eq!(glyphs(&view), [true; 3], "{view}");
    let (_, narrow) = run(&["doctor"], &[("LANG", "C"), ("COLUMNS", "80")]);
    let ascii = run(&["doctor", "--ascii"], &[]).1;
    for view in [&narrow, &ascii] {
        assert_eq!(glyphs(view), [false; 3], "{view}");
        assert!(view.contains("\n  x  explicit: "), "{view}");
        assert!(view.contains("\n    -> ajob ") || view.contains("\n    ->  ajob "));
    }
    let json = run(&["doctor", "--json"], &[]);
    assert_eq!(run(&["doctor", "--json", "--ascii"], &[]), json);
    // A path in a command is quoted for the shell and stays on one line.
    let root = root.to_str().unwrap().replace('\'', r"'\''");
    for line in narrow.lines() {
        assert!(cell_width(line) <= 80 || line.contains(&root), "{line}");
    }
    let (_, tiny) = run(&["doctor"], &[("COLUMNS", "30")]);
    let head: Vec<_> = tiny.lines().take(2).collect();
    assert_eq!(head, [" ajob Doctor", "  launchd simulation"]);
    for (columns, line) in [("19", " launchd simulation"), ("18", "launchd simulation")] {
        let (_, tiny) = run(&["doctor"], &[("COLUMNS", columns)]);
        assert_eq!(tiny.lines().nth(1), Some(line));
    }
    let wide = run(&["doctor"], &[("COLUMNS", "32")]).1;
    let head = wide.lines().next();
    assert_eq!(head, Some(" ajob Doctor  launchd simulation"));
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
fn a_change_whose_result_cannot_be_written_says_that_it_is_applied() {
    let f = standalone("/usr/bin/true");
    let applied = "the change is applied, do not repeat it: cannot write to stdout: ";
    for action in ["install", "rollback"] {
        let before = f.read(SCHEDULER);
        // A preview changes nothing, so it does not say so.
        let out = human(&f, &[action]).stdout(closed()).output().unwrap();
        let err = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{err}");
        assert!(err.contains(": cannot write to stdout: "), "{err}");
        assert!(!err.contains("applied"), "{err}");
        assert_eq!(f.read(SCHEDULER), before);

        let plan = f.call(&[action]);
        let fingerprint = plan["fingerprint"].as_str().unwrap();
        let out = human(&f, &[action, "--confirm", fingerprint])
            .stdout(closed())
            .output()
            .unwrap();
        let err = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{err}");
        assert!(err.contains(&format!("ajob: {action}: {applied}")), "{err}");
        assert_ne!(f.read(SCHEDULER), before);
    }
}

/// A pipe that is full, so that the next write to it waits for its reader.
fn full() -> (std::io::PipeReader, std::io::PipeWriter) {
    use std::{io::Write, os::fd::AsRawFd};
    let (reader, mut writer) = std::io::pipe().unwrap();
    let fd = writer.as_raw_fd();
    // SAFETY: the calls take no pointer, and the writer keeps the descriptor open.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    let set = |flags: i32| assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFL, flags) }, 0);
    set(flags | libc::O_NONBLOCK);
    while writer.write(b" ").is_ok() {}
    set(flags);
    (reader, writer)
}

#[test]
fn a_reader_that_stops_reading_does_not_hold_the_workspace() {
    use std::{io::Read, time::Duration};
    let f = standalone("/usr/bin/true");
    let start = std::time::Instant::now();
    let plan = f.call(&["install"]);
    let usual = start.elapsed();
    let install = [
        "install",
        "--confirm",
        plan["fingerprint"].as_str().unwrap(),
    ];
    for args in [
        &install[..],
        &["status"],
        &["status", "--json"],
        &["doctor"],
        &["next", "explicit", "--after", "1800000000"],
        &["run", "explicit"],
        &["tick"],
        &["jobs"],
        &["rollback"],
    ] {
        let (mut reader, writer) = full();
        let mut child = human(&f, args).stdout(writer).spawn().unwrap();
        // Long enough for the command to reach its output, also on a busy machine.
        std::thread::sleep(Duration::from_millis(700) + 10 * usual);
        // Fails when another process keeps the workspace for 2 seconds.
        let jobs = f.command(&["jobs"]).output().unwrap();
        // Still waiting, so the check above ran while nobody read.
        assert!(child.try_wait().unwrap().is_none(), "{args:?} has ended");
        let mut result = Vec::new();
        reader.read_to_end(&mut result).unwrap();
        // The guard has not run yet, which `doctor` reports as a failure.
        let code = i32::from(args == ["doctor"]);
        assert_eq!(child.wait().unwrap().code(), Some(code), "{args:?}");
        assert!(!text(&result).trim().is_empty(), "{args:?}");
        assert!(jobs.status.success(), "{args:?}: {}", text(&jobs.stderr));
    }
}

#[test]
fn a_stdout_open_only_for_reading_is_an_error() {
    let f = standalone("/usr/bin/true");
    f.write("old", "old content");
    let path = f.root().join("old");
    for args in [
        &["status"][..],
        &["doctor"],
        &["status", "--json"],
        &["doctor", "--json"],
        &["next", "explicit", "--after", "1800000000"],
        &["--help"],
        &["status", "--help"],
        &["--version"],
    ] {
        let file = fs::File::open(&path).unwrap();
        let out = human(&f, args).stdout(file).output().unwrap();
        let err = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {err}");
        assert!(err.contains(": cannot write to stdout: "), "{err}");
    }
    // Nothing is changed when the result cannot be told.
    let before = f.read(SCHEDULER);
    let plan = f.call(&["install"]);
    let fingerprint = plan["fingerprint"].as_str().unwrap();
    let out = human(&f, &["install", "--confirm", fingerprint])
        .stdout(fs::File::open(&path).unwrap())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(f.read(SCHEDULER), before);
    // The run is over and must not be repeated because of this error.
    f.apply(&["install"]);
    assert_ne!(f.read(SCHEDULER), before);
    let out = human(&f, &["run", "explicit"])
        .stdout(fs::File::open(&path).unwrap())
        .output()
        .unwrap();
    let id = f.json(RECEIPTS)["explicit"][0]["runId"].clone();
    let id = id.as_str().unwrap();
    let expected = format!("run succeeded, see receipt {id}: cannot write to stdout: ");
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains(&expected));
    // Nobody would see that the replies are lost.
    f.write(
        "ping",
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n",
    );
    let open = |name| fs::File::open(f.root().join(name)).unwrap();
    let mut server = human(&f, &["mcp"]);
    let out = server.stdin(open("ping")).stdout(open("old"));
    let out = out.output().unwrap();
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("mcp: cannot write to stdout: "), "{err}");
    assert_eq!(f.read("old"), "old content");

    let mut open = fs::File::options();
    let file = open.read(true).write(true).open(&path).unwrap();
    let status = human(&f, &["status"]).stdout(file).status().unwrap();
    assert!(status.success() && f.read("old").contains("ajob Status"));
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
fn an_ownership_conflict_replaces_the_suggested_install() {
    let f = standalone("/usr/bin/true");
    let shown = |f: &Fixture| {
        // Join the lines that a long workspace path continues.
        let out = human(f, &["status"]).output().unwrap();
        let words: Vec<_> = text(&out.stdout).split_whitespace().collect();
        words.join(" ")
    };
    assert!(shown(&f).contains("install --id explicit"), "{}", shown(&f));
    let jobs = f.read(JOBS);
    // The first job names an external schedule that is not there. The second
    // one has a schedule whose external owner it does not name.
    let unit = json!({"id": "explicit", "label": "org.example.other", "owner": "external",
        "active": true, "contents": "x"});
    for (label, units, reason) in [
        (
            "externalLabel = \"org.example.gone\"\n",
            json!([]),
            "unresolved registration",
        ),
        ("", json!([unit]), "unresolved legacy runner"),
    ] {
        f.write(JOBS, &format!("{jobs}{label}"));
        f.put(SCHEDULER, json!({ "units": units }));
        let view = shown(&f);
        assert!(!view.contains("install --id"), "{view}");
        let detail = format!("explicit: cannot be installed: {reason} ");
        assert!(view.contains(&detail), "{view}");
        let plan = f.call(&["install", "--id", "explicit"]);
        assert_eq!(plan["selected"], json!([]));
        assert_eq!(plan["excluded"]["explicit"], reason);
    }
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
