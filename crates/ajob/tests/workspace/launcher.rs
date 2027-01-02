//! Registrations of an ajob that Agent Suite installed. Each test copies the
//! binary into a Suite home inside its own workspace.
use super::live::{BACKEND, cmd, fixture, live};
use super::*;
use std::path::PathBuf;

/// What ajob 0.4.0 and 0.5.0 registered for `LEGACY_JOB`.
const LEGACY: [(&str, &str); 2] = [
    ("launchd", include_str!("registered-0.5.0-launchd.json")),
    ("systemd", include_str!("registered-0.5.0-systemd.json")),
];
const LEGACY_JOB: &str = r#"schema = 2
[[jobs]]
id = "explicit"
title = "Explicit schedule"
program = {command = "/bin/sh"}
schedule = {hour = 0, minute = 0, recoveryIntervalSeconds = 60, runAtLoad = true}
logs = {dir = "logs"}
"#;

struct Suite(PathBuf);

impl Suite {
    fn new(f: &Fixture) -> Self {
        // The home itself can contain the text that marks a package.
        let home = f
            .root()
            .canonicalize()
            .unwrap()
            .join("pkgs/ajob/x/pkgs/ajob");
        fs::create_dir_all(home.join("bin")).unwrap();
        fs::write(home.join("bin/ajob"), "").unwrap();
        Self(home)
    }

    fn launcher(&self) -> PathBuf {
        self.0.join("bin/ajob")
    }

    fn version(&self, version: &str) -> PathBuf {
        self.0.join("pkgs/ajob").join(version).join("ajob")
    }

    /// Without the receipt, the binary names its own path like 0.5.0 does.
    fn install(&self, version: &str, receipt: bool) -> PathBuf {
        let exe = self.version(version);
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::copy(AJOB, &exe).unwrap();
        if receipt {
            fs::write(exe.with_file_name(".suite.json"), "{}").unwrap();
        }
        exe
    }
}

/// The same command, run by another copy of ajob.
fn with(exe: &Path, command: &Command) -> Command {
    let mut c = Command::new(exe);
    c.args(command.get_args())
        .env_clear()
        .envs(command.get_envs().filter_map(|(k, v)| Some((k, v?))))
        .env("TZ", "UTC");
    c
}

fn ok(mut c: Command) -> Value {
    let out = c.output().unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{c:?} {error}");
    output(out)
}

fn reject(mut c: Command) -> String {
    let out = c.output().unwrap();
    assert!(!out.status.success(), "{c:?}");
    String::from_utf8(out.stderr).unwrap()
}

/// The text that `doctor` prints, and whether it passed.
fn doctor(exe: &Path, json: Command) -> (bool, String) {
    let mut c = Command::new(exe);
    c.args(json.get_args().filter(|arg| *arg != "--json"))
        .env_clear()
        .envs(json.get_envs().filter_map(|(k, v)| Some((k, v?))));
    let out = c.output().unwrap();
    (out.status.success(), String::from_utf8(out.stdout).unwrap())
}

fn apply(run: impl Fn(&[&str]) -> Command, action: &str) -> Value {
    let plan = ok(run(&[action]));
    let fingerprint = plan["fingerprint"].as_str().unwrap();
    let result = ok(run(&[action, "--confirm", fingerprint]));
    assert_eq!(result["applied"], true);
    result
}

fn names(f: &Fixture, program: &Path) -> bool {
    let program = program.to_str().unwrap();
    let units = f.json(SCHEDULER)["units"].as_array().unwrap().clone();
    assert_eq!(units.len(), 2);
    units
        .iter()
        .all(|u| u["contents"].as_str().unwrap().contains(program))
}

/// A simulated workspace with the registrations of ajob 0.5.0.
fn legacy(scheduler: &str, registered: &str) -> (Fixture, Suite, PathBuf) {
    let f = Fixture::new();
    fs::remove_file(f.root().join(MARU)).unwrap();
    f.write(JOBS, LEGACY_JOB);
    let suite = Suite::new(&f);
    let exe = suite.install("9.9.9", true);
    f.put(SCHEDULER, json!({"units": []}));
    let plan = ok(with(&exe, &cmd(&f, &["--scheduler", scheduler, "install"])));
    let label = plan["units"][0]["label"].as_str().unwrap();
    let hash = label
        .split(['.', '-'])
        .find(|part| part.len() == 16)
        .unwrap();
    let units = registered
        .replace("EXE", suite.version("0.5.0").to_str().unwrap())
        .replace("ROOT", f.root().canonicalize().unwrap().to_str().unwrap())
        .replace("HASH", hash);
    let units: Value = serde_json::from_str(&units).unwrap();
    f.put(SCHEDULER, json!({"units": units}));
    (f, suite, exe)
}

#[test]
fn registrations_of_0_5_0_work_and_move_to_the_launcher() {
    for (scheduler, registered) in LEGACY {
        let (f, suite, exe) = legacy(scheduler, registered);
        let run = |args: &[&str]| {
            with(
                &exe,
                &cmd(&f, &[&["--scheduler", scheduler], args].concat()),
            )
        };
        let old = suite.install("0.5.0", false);
        let before = f.json(SCHEDULER);
        let status = ok(run(&["status"]));
        assert_eq!(
            status["pinned"],
            json!({"explicit": "0.5.0", "guard": "0.5.0"})
        );
        assert_eq!(status["drift"], json!({}));

        let plan = ok(run(&["install", "--id", "explicit"]));
        assert_eq!(plan["selected"], json!([]));
        let reason = plan["excluded"]["explicit"].as_str().unwrap();
        assert!(reason.contains("without --id"), "{reason}");
        // The text names the version and exactly one command.
        let (_, text) = doctor(&exe, run(&["doctor"]));
        assert!(text.contains("registrations run ajob 0.5.0 only"), "{text}");
        assert_eq!(text.matches(" install").count(), 1, "{text}");

        // Without its executable, the same command still moves the job. That
        // includes a run whose end nobody could record any more.
        fs::remove_file(&old).unwrap();
        let gone = json!({"pid": 999_999_999, "start": "gone"});
        f.put(
            RECEIPTS,
            json!({"explicit": [{
                "requestId": "r", "runId": "r", "source": "calendar", "jobRevision": "r",
                "admittedAt": 1, "startedAt": 1, "processOutcome": "running",
                "verificationOutcome": "notRequested", "owner": gone, "child": gone
            }]}),
        );
        let status = ok(run(&["status"]));
        assert_eq!(
            status["drift"]["explicit"],
            "its executable, ajob 0.5.0, is gone"
        );
        let (passed, text) = doctor(&exe, run(&["doctor"]));
        assert!(!passed && text.contains("ajob 0.5.0, is gone"), "{text}");
        assert_eq!(text.matches(" install").count(), 1, "{text}");

        let plan = apply(run, "install");
        assert_eq!(
            plan["moves"],
            json!({"explicit": "0.5.0", "guard": "0.5.0"})
        );
        let warned = |plan: &Value| {
            let warnings = plan["warnings"]["explicit"].to_string();
            assert!(
                warnings.contains("its recovery interval starts again"),
                "{warnings}"
            );
        };
        warned(&plan);
        assert!(names(&f, &suite.launcher()));
        f.put(RECEIPTS, json!({}));
        let status = ok(run(&["status"]));
        assert!(status.get("pinned").is_none());
        assert_eq!(status["drift"], json!({}));

        let error = reject(run(&["rollback"]));
        // The first command makes the old version current, the second undoes that.
        let this = env!("CARGO_PKG_VERSION");
        assert!(
            error.contains(&format!(
                "Run: asuite install ajob --version 0.5.0 && asuite install ajob --version {this}\n"
            )),
            "{error}"
        );
        suite.install("0.5.0", false);
        // An ajob outside the Suite cannot check what it would restore.
        let outside = cmd(&f, &["--scheduler", scheduler, "rollback"]);
        let error = reject(with(Path::new(AJOB), &outside));
        assert!(error.contains("cannot check the registrations"), "{error}");
        warned(&ok(run(&["rollback"])));
        apply(run, "rollback");
        assert_eq!(f.json(SCHEDULER)["units"], before["units"]);
    }
}

#[test]
fn other_differences_are_never_moved() {
    for (scheduler, registered) in LEGACY {
        let (f, suite, exe) = legacy(scheduler, registered);
        suite.install("0.5.0", false);
        let run = |args: &[&str]| {
            with(
                &exe,
                &cmd(&f, &[&["--scheduler", scheduler], args].concat()),
            )
        };
        // The job also differs in its schedule, so only the guard is as 0.5.0 left it.
        f.write(JOBS, &LEGACY_JOB.replace("minute = 0", "minute = 1"));
        let status = ok(run(&["status"]));
        assert_eq!(status["pinned"], json!({"guard": "0.5.0"}));
        assert_eq!(
            status["drift"]["explicit"],
            "missing, duplicate or mismatched unit"
        );
        let plan = ok(run(&["install"]));
        assert_eq!(plan["units"], json!([]));
        assert!(
            plan["excluded"]["explicit"]
                .as_str()
                .unwrap()
                .contains("these differ: explicit")
        );
        // `doctor` does not suggest what would be refused.
        let (passed, text) = doctor(&exe, run(&["doctor"]));
        assert!(!passed && text.contains("Settle the other"), "{text}");
        assert_eq!(text.matches(" install").count(), 0, "{text}");
    }
}

#[test]
fn a_registration_that_cannot_render_leaves_other_installs_alone() {
    let (f, _suite, exe) = legacy(LEGACY[0].0, LEGACY[0].1);
    f.put(SCHEDULER, json!({"units": []}));
    let run = |args: &[&str]| {
        with(
            &exe,
            &cmd(&f, &[&["--scheduler", "launchd"], args].concat()),
        )
    };
    apply(run, "install");
    let other = LEGACY_JOB
        .trim_start_matches("schema = 2")
        .replace("explicit", "other");
    let edited = LEGACY_JOB.replace("hour = 0, minute = 0", "cron = \"0 0 * * *\"");
    f.write(JOBS, &format!("{edited}{other}"));
    let plan = ok(run(&["install", "--id", "other"]));
    assert_eq!(plan["selected"], json!(["other"]));
}

#[test]
fn a_missing_launcher_stops_a_registration() {
    let (f, suite, exe) = legacy(LEGACY[0].0, LEGACY[0].1);
    f.put(SCHEDULER, json!({"units": []}));
    fs::remove_file(suite.launcher()).unwrap();
    let before = f.durable();
    let error = reject(with(&exe, &cmd(&f, &["--scheduler", "launchd", "install"])));
    assert!(
        error.contains(suite.launcher().to_str().unwrap()),
        "{error}"
    );
    assert_eq!(before, f.durable());
}

#[test]
fn live_registrations_move_and_roll_back_before_the_release() {
    let f = fixture();
    // About twelve hours from now, so that no fire is near.
    let hour = Command::new("date")
        .arg("+%H")
        .env_remove("TZ")
        .output()
        .unwrap();
    let hour: u8 = String::from_utf8(hour.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let hour = (hour + 12) % 24;
    let jobs = f.read(JOBS);
    f.write(JOBS, &jobs.replace("hour = 0", &format!("hour = {hour}")));
    let suite = Suite::new(&f);
    let old = suite.install("0.5.0", false);
    let new = suite.install("9.9.9", true);
    let by = |exe: &Path, args: &[&str]| {
        let mut c = with(exe, &live(&f, args));
        c.env_remove("TZ");
        c
    };

    apply(|args| by(&old, args), "install");
    assert!(names(&f, &old));
    f.write("stacking", "");
    f.write("mutations", "");
    let status = ok(by(&new, &["status"]));
    assert_eq!(status["drift"], json!({}));
    assert_eq!(status["pinned"].as_object().unwrap().len(), 2);

    // The timer does not follow the time zone of this command.
    let mut elsewhere = by(&new, &["install"]);
    elsewhere.env("TZ", "Pacific/Kiritimati");
    let error = reject(elsewhere);
    assert!(error.contains("Retry without TZ"), "{error}");

    // systemd knows when its timer fires, and ajob believes it.
    if BACKEND == "systemd" {
        let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_micros() as u64;
        for (next, reason) in [
            (now + 50_000_000, "fires within 60 seconds by its timer"),
            (u64::MAX, "names no next fire for explicit"),
        ] {
            f.write("next", &format!("{next}\n"));
            let error = reject(by(&new, &["install"]));
            assert!(error.contains(reason), "{error}");
        }
        fs::remove_file(f.root().join("next")).unwrap();
        let asked = f.read("trace");
        let asked = asked.lines().last().unwrap();
        let object = "org.freedesktop.systemd1 /org/freedesktop/systemd1/unit/ajob_2d";
        assert!(asked.contains(object), "{asked}");
        let property = "_2dexplicit_2etimer org.freedesktop.systemd1.Timer NextElapseUSecRealtime";
        assert!(asked.ends_with(property), "{asked}");
    }

    // The manager refuses the new guard, and then also the old one.
    f.write("fail", "");
    let plan = ok(by(&new, &["install"]));
    let confirm = [
        "install",
        "--confirm",
        plan["fingerprint"].as_str().unwrap(),
    ];
    reject(by(&new, &confirm));
    fs::remove_file(f.root().join("fail")).unwrap();
    assert!(names(&f, &old));
    let held = ok(by(&new, &["status"]));
    assert!(held["drift"]["workspace"].is_string(), "{held}");
    apply(|args| by(&new, args), "rollback");
    assert_eq!(ok(by(&old, &["status"]))["drift"], json!({}));

    f.write("mutations", "");
    let plan = apply(|args| by(&new, args), "install");
    assert!(names(&f, &suite.launcher()));
    let label = |i: usize| plan["units"][i]["label"].as_str().unwrap().to_owned();
    let (job, guard) = (label(0), label(1));
    assert_eq!(
        f.read("mutations").lines().collect::<Vec<_>>(),
        [
            format!("remove {job}"),
            format!("add {job}"),
            format!("remove {guard}"),
            format!("add {guard}"),
        ],
        "{BACKEND}"
    );
    assert_eq!(ok(by(&new, &["status"]))["drift"], json!({}));

    // Someone deleted a timer and followed the guidance to stop it.
    if BACKEND == "systemd" {
        fs::remove_file(f.root().join("host").join(&job)).unwrap();
        let units = f.root().join("home/custom/systemd/user");
        fs::remove_file(units.join(format!("{job}.timer"))).unwrap();
    }
    // First the registration, then the release.
    apply(|args| by(&new, args), "rollback");
    assert!(names(&f, &old));
    fs::remove_file(&new).unwrap();
    assert_eq!(ok(by(&old, &["status"]))["drift"], json!({}));
    apply(|args| by(&old, args), "rollback");
    assert!(!f.root().join(SCHEDULER).exists());
}
