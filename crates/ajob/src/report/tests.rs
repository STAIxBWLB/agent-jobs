use super::*;
use ajob_core::{Fire, Outcome, Source, Verification};
use staix_cli_output::cell_width;

const NOW: u64 = 1_800_000_000;
const HOUR: u64 = 3600;

fn found(
    inventory: Inventory,
    fire: Option<(u64, Option<Outcome>)>,
    state: Verified,
    reason: &'static str,
) -> Diagnosis {
    Diagnosis {
        inventory,
        fire: Fire {
            due_at: fire.map(|(hours, _)| NOW - hours * HOUR),
            outcome: fire.and_then(|(_, outcome)| outcome),
            source: Some(Source::Calendar),
            run_id: None,
        },
        verification: Verification {
            state,
            reason,
            verification_outcome: None,
        },
    }
}

/// One job in every state that the report distinguishes.
fn every_state() -> Health {
    use Inventory::*;
    let mut health = Health::default();
    let mut all = std::collections::BTreeMap::new();
    let ok = "scheduled run succeeded for the due fire";
    let none = "no scheduled receipt";
    let exited = Some((2, Some(Outcome::Exited)));
    for (id, state, diagnosis) in [
        (
            "a-ok",
            "healthy",
            found(Aligned, exited, Verified::Verified, ok),
        ),
        (
            "b-unknown",
            "healthy",
            found(Aligned, Some((0, None)), Verified::Unknown, none),
        ),
        (
            "c-warned",
            "healthy",
            found(
                Aligned,
                Some((50, Some(Outcome::TimedOut))),
                Verified::Failed,
                "scheduled run did not succeed",
            ),
        ),
        (
            "d-failed",
            "successful run required",
            found(Aligned, Some((30, None)), Verified::Unknown, none),
        ),
    ] {
        health.confirmed.insert(id.into(), state);
        all.insert(id.into(), diagnosis);
    }
    for (id, reason, inventory) in [
        ("e-drift", "registration file differs", Drift),
        (
            "f-new",
            "missing, duplicate or mismatched unit",
            Unregistered,
        ),
    ] {
        health.drift.insert(id.into(), reason.into());
        all.insert(id.into(), found(inventory, exited, Verified::Verified, ok));
    }
    let undeclared = "no current declaration";
    for (id, reason) in [("g-legacy", "awaiting import"), ("h-off", "disabled")] {
        health.deferred.insert(id.into(), reason);
        all.insert(
            id.into(),
            found(Unregistered, None, Verified::Unknown, undeclared),
        );
    }
    health.drift.insert(
        "guard".into(),
        "missing or mismatched workspace guard".into(),
    );
    health.diagnosis = Some(all);
    health
}

fn call(workspace: &str) -> Invocation<'_> {
    Invocation {
        workspace: Path::new(workspace),
        scheduler: "launchd",
        live: true,
        doctor: true,
    }
}

fn text(health: &Health, call: &Invocation, columns: Option<usize>, ascii: bool) -> String {
    let lines = build(health, call, NOW, columns, ascii).and_then(|r| r.render(false));
    lines.unwrap().join("\n")
}

#[test]
fn golden_report() {
    let health = every_state();
    assert!(!health.healthy());
    let plain = text(&health, &call("/w"), Some(80), false);
    assert_eq!(plain, include_str!("golden.txt").trim_end_matches('\n'));
    let color = build(&health, &call("/w"), NOW, Some(80), false)
        .and_then(|r| r.render(true))
        .unwrap()
        .join("\n");
    let expected = include_str!("golden-color.txt").trim_end_matches('\n');
    assert_eq!(color.replace('\x1b', "<ESC>"), expected);
    let ascii = text(&health, &call("/w"), Some(80), true);
    assert!(ascii.is_ascii(), "{ascii}");
    assert_eq!(
        text(&health, &call("/w"), None, false).lines().next(),
        plain.lines().next()
    );
}

#[test]
fn summary_shows_failures_exactly_when_doctor_fails() {
    let mut health = every_state();
    health.drift.clear();
    health.confirmed.remove("d-failed");
    let all = health.diagnosis.as_mut().unwrap();
    all.retain(|id, _| !["d-failed", "e-drift", "f-new"].contains(&id.as_str()));
    assert!(health.healthy());
    let passing = text(&health, &call("/w"), Some(80), true);
    let summary = passing.lines().last().unwrap();
    assert!(!summary.contains("failed"), "{summary}");
    assert!(summary.contains("1 warning") && summary.contains("1 unknown"));

    // Drift that belongs to no job still counts.
    let guard = "missing or mismatched workspace guard";
    health.drift.insert("guard".into(), guard.into());
    let failing = text(&health, &call("/w"), Some(80), true);
    assert!(failing.lines().last().unwrap().contains("1 failed"));

    let status = Invocation {
        doctor: false,
        ..call("/w")
    };
    let view = text(&health, &status, Some(80), true);
    assert!(!view.lines().last().unwrap().contains("1 failed"));
}

#[test]
fn an_unfinished_change_offers_only_the_rollback_preview() {
    let mut health = every_state();
    let reason = "unfinished change, review rollback";
    health.drift.insert("workspace".into(), reason.into());
    health.unfinished = true;
    let rollback = |health: &Health, failed: usize| {
        let shown = text(health, &call("/w"), None, true);
        assert_eq!(shown.matches(reason).count(), 1, "{shown}");
        assert!(shown.contains(&format!("workspace: {reason}")), "{shown}");
        let summary = shown.lines().last().unwrap();
        assert!(summary.contains(&format!("{failed} failed")), "{shown}");
        let next: Vec<_> = shown.lines().filter(|l| l.contains("->")).collect();
        assert_eq!(next.len(), 1, "{shown}");
        assert!(next[0].ends_with("ajob --workspace /w --scheduler launchd --live rollback"));
    };
    rollback(&health, 5);

    // A job may have the same ID, with a reason of its own or without one.
    let job = || found(Inventory::Drift, None, Verified::Unknown, "none");
    let all = health.diagnosis.as_mut().unwrap();
    all.insert("workspace".into(), job());
    rollback(&health, 5);
    let own = "registration file differs";
    health.drift.insert("workspace".into(), own.into());
    rollback(&health, 6);

    // Its drift alone is not an unfinished change.
    health.unfinished = false;
    let shown = text(&health, &call("/w"), None, true);
    assert!(shown.contains(&format!("workspace: {own}")), "{shown}");
    assert!(shown.contains("install --id f-new") && shown.contains("--id g-legacy"));
    assert!(!shown.contains("rollback"), "{shown}");
}

#[test]
fn pinned_registrations_share_one_warning_and_one_command() {
    let mut health = every_state();
    health.drift.clear();
    health.confirmed.remove("d-failed");
    let all = health.diagnosis.as_mut().unwrap();
    all.retain(|id, _| !["d-failed", "e-drift", "f-new"].contains(&id.as_str()));
    for (id, version) in [
        ("a-ok", "0.4.0"),
        ("b-unknown", "0.5.0"),
        ("guard", "0.5.0"),
    ] {
        health.pinned.insert(id.into(), version.into());
    }
    assert!(health.healthy());
    let shown = text(&health, &call("/w"), None, true);
    assert_eq!(
        shown
            .matches("registrations run ajob 0.4.0, 0.5.0 only")
            .count(),
        1,
        "{shown}"
    );
    let next: Vec<_> = shown.lines().filter(|l| l.contains("->")).collect();
    assert_eq!(next.len(), 1, "{shown}");
    assert!(next[0].ends_with("ajob --workspace /w --scheduler launchd --live install"));
    assert!(
        shown.lines().last().unwrap().contains("2 warnings"),
        "{shown}"
    );

    // The move would be refused, so it is not suggested yet.
    health.move_blocked = true;
    let shown = text(&health, &call("/w"), None, true);
    assert!(shown.contains("Settle the other failed"), "{shown}");
    assert!(!shown.contains("->"), "{shown}");

    // An unfinished change comes first.
    health.unfinished = true;
    let shown = text(&health, &call("/w"), None, true);
    assert!(!shown.contains("registrations run ajob"), "{shown}");
}

#[test]
fn doctor_says_when_it_checked_nothing() {
    let last = |health: &Health| {
        let shown = text(health, &call("/w"), Some(80), true);
        shown.lines().last().unwrap().to_owned()
    };
    let mut health = Health {
        diagnosis: Some(Default::default()),
        ..Default::default()
    };
    assert_eq!(last(&health), "No jobs checked");
    // A deferred job is not a checked job.
    health.deferred.insert("h-off".into(), "disabled");
    let off = found(Inventory::Unregistered, None, Verified::Unknown, "none");
    let all = health.diagnosis.as_mut().unwrap();
    all.insert("h-off".into(), off);
    assert!(health.healthy());
    assert_eq!(last(&health), "No jobs checked");
}

#[test]
fn a_long_job_id_stays_on_one_table_line() {
    let mut health = every_state();
    let id = "a-very-long-job-id-of-more-than-32-cells";
    let reason = "registration file differs";
    let drift = found(Inventory::Drift, None, Verified::Unknown, "none");
    health.drift.insert(id.into(), reason.into());
    health.diagnosis.as_mut().unwrap().insert(id.into(), drift);
    let shown = text(&health, &call("/w"), Some(80), true);
    assert!(shown.contains(&format!("{id}: {reason}")), "{shown}");
    let (_, table) = shown.split_once("Jobs").unwrap();
    let mut rows = table.lines().filter(|l| l.contains("a-very"));
    let row = rows.next().unwrap();
    assert!(
        row.contains("...  failed") && rows.next().is_none(),
        "{shown}"
    );
    assert!(!table.contains("cells"), "{shown}");
}

#[test]
fn a_job_named_like_an_empty_cell_keeps_its_column() {
    let mut health = Health::default();
    let off = found(Inventory::Unregistered, None, Verified::Unknown, "none");
    health.deferred.insert("-".into(), "disabled");
    health.diagnosis = Some([("-".to_owned(), off)].into());
    let shown = text(&health, &call("/w"), Some(80), true);
    assert!(shown.contains("JOB  STATE"), "{shown}");
    assert!(shown.contains("'-'  deferred"), "{shown}");
}

#[test]
fn a_suggested_command_fits_the_width_when_its_path_does() {
    let health = every_state();
    for cells in [40, 71, 72, 73, 78, 79, 80] {
        let path = format!("/{}", "w".repeat(cells - 1));
        let shown = text(&health, &call(&path), Some(80), false);
        let (_, steps) = shown.split_once("Attention").unwrap();
        assert!(steps.contains(&path), "{shown}");
        assert!(steps.lines().all(|l| cell_width(l) <= 80), "{shown}");
    }
}

/// What a report suggests for one new job.
fn install(id: &str, call: &Invocation, columns: usize) -> String {
    let mut health = Health::default();
    let new = found(Inventory::Unregistered, None, Verified::Unknown, "none");
    let reason = "missing, duplicate or mismatched unit";
    health.drift.insert(id.into(), reason.into());
    health.diagnosis = Some([(id.to_owned(), new)].into());
    let shown = text(&health, call, Some(columns), true);
    let (_, step) = shown.split_once("  -> ").unwrap();
    format!("  -> {}", step.split("\n\n").next().unwrap())
}

#[test]
fn a_suggested_command_fits_the_width_with_a_long_id_and_path() {
    for columns in [40, 80] {
        for (id, path) in (1..=columns).flat_map(|id| (1..=columns).map(move |path| (id, path))) {
            // Only one of two arguments of the full width can go last.
            if id == columns && path == columns {
                continue;
            }
            let path = format!("/{}", "w".repeat(path - 1));
            for (scheduler, live) in [("launchd", true), ("systemd", false)] {
                let call = Invocation {
                    scheduler,
                    live,
                    ..call(&path)
                };
                let step = install(&"j".repeat(id), &call, columns);
                assert!(step.lines().all(|l| cell_width(l) <= columns), "{step}");
            }
        }
    }
}

#[test]
fn a_shell_reads_the_arguments_of_a_wrapped_command() {
    for id in [70, 77, 78, 79, 80].map(|cells| "j".repeat(cells)) {
        for (first, cells) in [("/", 40), ("/", 78), ("/", 79), ("/", 80), ("-", 66)] {
            let path = format!("{first}{}", "w".repeat(cells - 1));
            let step = install(&id, &call(&path), 80);
            let script = step.replacen("  -> ajob", "printf '%s\\n'", 1);
            let mut shell = std::process::Command::new("/bin/sh");
            let out = shell.arg("-c").arg(&script).output().unwrap();
            let words = String::from_utf8(out.stdout).unwrap();
            let words: Vec<_> = words.lines().collect();
            assert!(words.windows(2).any(|w| w == ["--id", &id]), "{script}");
            let attached = format!("--workspace={path}");
            let apart = words.windows(2).any(|w| w == ["--workspace", &path]);
            assert!(apart || words.contains(&&*attached), "{script}");
            assert_eq!(words.len(), if apart { 8 } else { 7 }, "{script}");
        }
    }
}

#[test]
fn a_narrow_summary_keeps_every_count() {
    let health = every_state();
    for (ascii, compact) in [(false, "✗ 4  ⚠ 1  ? 1  ✓ 1"), (true, "x 4  ! 1  ? 1  ok 1")] {
        let last = |columns| {
            let shown = text(&health, &call("/w"), Some(columns), ascii);
            shown.lines().last().unwrap().to_owned()
        };
        assert_eq!(last(40), compact);
        assert!(last(80).contains("1 warning"));
    }
}

#[test]
fn a_drifted_guard_offers_no_install() {
    let mut health = every_state();
    assert!(text(&health, &call("/w"), Some(80), true).contains("install --id"));
    health.guard_blocks = true;
    assert!(!text(&health, &call("/w"), Some(80), true).contains("->"));
}

#[test]
fn a_path_that_cannot_be_shown_gets_no_command() {
    let health = every_state();
    for path in ["/a\tb", "/a\rb", "/a\nb", "/a\x1b[31mb", "/a\u{85}b"] {
        assert!(call(path).command("rollback", None).is_none(), "{path:?}");
        let shown = text(&health, &call(path), Some(80), true);
        assert!(!shown.contains("->"), "{shown}");
    }
    assert!(call("/가 나").command("rollback", None).is_some());
}

#[test]
fn eighty_columns_hold_long_paths_and_reasons() {
    let mut health = every_state();
    let long = "cannot read the registration file of this job because ".repeat(4);
    health.drift.insert("e-drift".into(), long);
    // Longer than the terminal, but no single argument is.
    let path = format!("/{}", "directory with spaces/".repeat(6));
    let shown = text(&health, &call(&path), Some(80), false);
    let argument = quote(&path);
    for line in shown.lines() {
        assert!(cell_width(line) <= 80 || line.contains(&argument), "{line}");
    }
    let short = text(&health, &call("/Users/person/workspace"), Some(80), false);
    assert!(short.lines().all(|l| cell_width(l) <= 80), "{short}");
}

#[test]
fn suggested_commands_quote_the_workspace() {
    assert_eq!(quote("/a/b-c_1.d"), "/a/b-c_1.d");
    assert_eq!(quote("/it's here"), r"'/it'\''s here'");
    assert_eq!(quote("/a;$(id)"), "'/a;$(id)'");
    // zsh would run this one through its command lookup.
    assert_eq!(option("--workspace", "=sh"), "--workspace '=sh'");
    // A leading hyphen would read as an option.
    assert_eq!(option("--id", "daily"), "--id daily");
    assert_eq!(option("--id", "-daily"), "--id=-daily");
    assert_eq!(option("--workspace", "-my team"), "--workspace='-my team'");
}

#[test]
fn a_command_line_that_does_not_parse_still_sets_the_color() {
    let color = |line: &str| {
        let args: Vec<_> = line.split(' ').map(Into::into).collect();
        Color::requested(&args)
    };
    assert!(matches!(color("ajob nope --color=never"), Color::Never));
    assert!(matches!(color("ajob --color always nope"), Color::Always));
    for line in ["ajob nope", "ajob --color", "ajob --color=loud"] {
        assert!(matches!(color(line), Color::Auto), "{line}");
    }
}

#[test]
fn only_a_terminal_marks_the_error_line() {
    let plain = "ajob: status: no such file";
    let text = |tty, colored| error_text("status", "no such file", tty, colored, false);
    assert_eq!(text(false, false), plain);
    assert_eq!(text(false, true), plain);
    let marked = text(true, false);
    assert!(marked.ends_with(plain) && !marked.is_ascii());
    let ascii = error_text("status", "no such file", true, false, true);
    assert!(ascii.ends_with(plain) && ascii.len() > plain.len() && ascii.is_ascii());
    let colored = text(true, true);
    assert!(colored.starts_with("\x1b[1;31m") && colored.ends_with(&format!("\x1b[0m{plain}")));
}
