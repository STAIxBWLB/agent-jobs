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
    assert_eq!(run(&["status", "--diagnose"], &[]).1, view);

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
    let missing = Command::new(AJOB).arg("status").output().unwrap();
    assert_eq!(missing.status.code(), Some(2));
    assert!(text(&missing.stderr).contains("specify --workspace"));

    for args in [&["--help"][..], &["--version"], &["help", "status"]] {
        let out = human(&f, args).output().unwrap();
        assert!(out.status.success() && out.stderr.is_empty(), "{args:?}");
    }

    f.write(SCHEDULER, "broken");
    let out = human(&f, &["doctor"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).starts_with("ajob: doctor: "));
    assert!(out.stdout.is_empty());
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
