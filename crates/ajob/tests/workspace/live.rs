//! Every invocation uses an empty environment, a private home and a PATH
//! containing only these two test scripts. Neither script delegates to a manager.
use super::*;
use std::{
    os::unix::fs::{PermissionsExt, symlink},
    path::PathBuf,
};

const MAC: bool = cfg!(target_os = "macos");
pub(super) const BACKEND: &str = if MAC { "launchd" } else { "systemd" };
const JOURNAL: &str = ".ajob/recovery.json";
const MANAGER: &str = r#"#!/bin/sh
set -eu
cd "$ROOT"
echo "$*" >> trace
case "$1" in
    print)
        label=${2##*/}
        [ -f "host/$label" ] || exit 113
        if [ -f "pending-$label" ]; then
            [ -f "$HOME/Library/LaunchAgents/$label.plist" ] || exit 96
            /bin/rm "pending-$label" "host/$label"
            echo "$label" >> waited
        fi
        exit 0 ;;
    bootstrap) label=${3##*/}; label=${label%.plist}; op=add ;;
    bootout) label=${2##*/}; op=remove ;;
    --user)
        case "$2" in
            is-enabled|is-active)
                case "$3" in *.service) exit 4 ;; esac
                [ -f "host/${3%.timer}" ] || exit 4
                exit 0 ;;
            daemon-reload) exit 0 ;;
            get-property)
                # The object path writes "-" as "_2d" and "." as "_2e".
                name=${4##*/}
                name=${name%_2etimer}
                label=
                while [ "$name" != "${name#*_2d}" ]; do
                    label="$label${name%%_2d*}-"
                    name=${name#*_2d}
                done
                [ -f "host/$label$name" ] || exit 98
                next=4102444800000000
                [ ! -f next ] || read -r next < next
                echo "t $next"
                exit 0 ;;
            stop) label=${3%.timer}; op=remove ;;
            enable|disable)
                [ "$3" = --now ]
                label=${4%.timer}
                if [ "$2" = disable ]; then
                    [ -f "$XDG_CONFIG_HOME/systemd/user/$4" ] || exit 97
                    /bin/rm -f "$XDG_CONFIG_HOME/systemd/user/timers.target.wants/$4"
                fi
                if [ "$2" = enable ]; then op=add; else op=remove; fi ;;
            *) exit 91 ;;
        esac ;;
    *) exit 92 ;;
esac
[ -s .ajob/recovery.json ] || exit 93
case "$op" in
    add)
        [ ! -e .ajob/scheduler.json ] || [ -f stacking ] || exit 94
        if [ -f host/"$label" ]; then exit 95; fi
        : > "host/$label"
        echo "add $label" >> mutations
        case "$label" in
            *explicit*)
                if [ -f fire ]; then
                    ( set +e
                      "$AJOB" --workspace "$ROOT" --live --scheduler "$BACKEND" exec explicit
                      echo "$?" > result; /bin/mv result fired ) </dev/null >/dev/null 2>&1 &
                fi ;;
            *guard*)
                if [ -f fail ]; then echo "registration rejected" >&2; exit 42; fi ;;
        esac ;;
    remove)
        if [ -f bootout-code ]; then
            read -r code < bootout-code
            : > "pending-$label"
            exit "$code"
        fi
        if [ -f stuck ]; then echo "removal rejected" >&2; exit 43; fi
        if [ -f slow ]; then echo "waiting for exit" >&2; exec /bin/sleep 30; fi
        /bin/rm -f "host/$label"
        echo "remove $label" >> mutations ;;
esac
"#;

pub(super) fn fixture() -> Fixture {
    let f = standalone("/bin/sh");
    fs::remove_file(f.root().join(SCHEDULER)).unwrap();
    f.write(
        JOBS,
        &f.read(JOBS).replace(
            "command =",
            r#"args = ["-c","echo ran >> marker"], command ="#,
        ),
    );
    for dir in ["bin", "host"] {
        fs::create_dir(f.root().join(dir)).unwrap();
    }
    for name in ["launchctl", "systemctl", "busctl"] {
        let script = f.root().join("bin").join(name);
        fs::write(&script, MANAGER).unwrap();
        fs::set_permissions(script, fs::Permissions::from_mode(0o700)).unwrap();
    }
    f
}

pub(super) fn cmd(f: &Fixture, args: &[&str]) -> Command {
    let root = f.root().canonicalize().unwrap();
    let mut c = f.command(args);
    c.env_clear()
        .env("PATH", root.join("bin"))
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("home/custom"))
        .env("ROOT", root)
        .env("AJOB", AJOB)
        .env("BACKEND", BACKEND);
    c
}

pub(super) fn live(f: &Fixture, args: &[&str]) -> Command {
    cmd(f, &[&["--live", "--scheduler", BACKEND], args].concat())
}

/// The same command without `--json`.
fn human(json: &Command) -> Command {
    let mut c = Command::new(AJOB);
    c.args(json.get_args().filter(|arg| *arg != "--json"))
        .env_clear()
        .envs(json.get_envs().filter_map(|(k, v)| Some((k, v?))));
    c
}

fn ok(c: &mut Command) -> Value {
    let out = c.output().unwrap();
    assert!(
        out.status.success(),
        "{c:?} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    output(out)
}

fn reject(c: &mut Command) -> String {
    let out = c.output().unwrap();
    assert!(!out.status.success(), "{c:?}");
    check_redaction(&out);
    String::from_utf8(out.stderr).unwrap()
}

fn apply(f: &Fixture, action: &str) -> Value {
    let plan = ok(&mut live(f, &[action]));
    let result = ok(&mut live(
        f,
        &[action, "--confirm", plan["fingerprint"].as_str().unwrap()],
    ));
    assert_eq!(result["applied"], true);
    result
}

fn files(plan: &Value) -> Vec<PathBuf> {
    plan["registrations"]
        .as_object()
        .unwrap()
        .values()
        .flat_map(|o| o["files"].as_object().unwrap().keys().map(PathBuf::from))
        .collect()
}

fn removed(f: &Fixture, plan: &Value) {
    assert!(!f.root().join(SCHEDULER).exists());
    assert!(files(plan).iter().all(|p| !p.exists()));
    assert_eq!(fs::read_dir(f.root().join("host")).unwrap().count(), 0);
    assert_eq!(f.json(JOURNAL), json!([]));
    let list = ok(&mut cmd(f, &["jobs"]));
    assert_eq!(list["mode"], Value::Null);
    assert_eq!(list["jobs"][0]["inventory"], "unregistered");
}

#[cfg(target_os = "macos")]
#[test]
fn bootout_transient_codes_still_require_print_to_confirm_absence() {
    for code in [3, 36, 113, 42] {
        let f = fixture();
        let plan = apply(&f, "install");
        f.write("bootout-code", &format!("{code}\n"));
        if code == 42 {
            let preview = ok(&mut live(&f, &["rollback"]));
            let error = reject(&mut live(
                &f,
                &[
                    "rollback",
                    "--confirm",
                    preview["fingerprint"].as_str().unwrap(),
                ],
            ));
            assert!(error.contains("exit status 42"), "{error}");
            assert!(files(&plan).iter().all(|file| file.exists()));
        } else {
            apply(&f, "rollback");
            assert_eq!(f.read("waited").lines().count(), 2);
            removed(&f, &plan);
        }
    }
}

#[test]
fn missing_files_require_manual_removal_before_rollback() {
    let cases: &[&[&str]] = if MAC {
        &[&["plist"]]
    } else {
        &[&["timer"], &["service"], &["timer", "service"]]
    };
    for missing in cases {
        let f = fixture();
        let plan = apply(&f, "install");
        let label = plan["units"][0]["label"].as_str().unwrap();
        let dir = PathBuf::from(
            plan["registrations"][label]["files"]
                .as_object()
                .unwrap()
                .keys()
                .next()
                .unwrap(),
        );
        let dir = dir.parent().unwrap();
        let link = dir
            .join("timers.target.wants")
            .join(format!("{label}.timer"));
        if !MAC {
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            for tool in ["unlink", "readlink"] {
                symlink(format!("/usr/bin/{tool}"), f.root().join("bin").join(tool)).unwrap();
            }
            symlink(format!("../{label}.timer"), &link).unwrap();
        }
        let preview = ok(&mut live(&f, &["rollback"]));
        for ext in *missing {
            fs::remove_file(dir.join(format!("{label}.{ext}"))).unwrap();
        }
        let before = f.durable();
        let error = reject(&mut live(&f, &["rollback"]));
        assert!(error.contains("preview rollback again"), "{error}");
        assert_eq!(
            error,
            reject(&mut live(
                &f,
                &[
                    "rollback",
                    "--confirm",
                    preview["fingerprint"].as_str().unwrap()
                ]
            ))
        );
        assert_eq!(before, f.durable());
        assert!(f.root().join("host").join(label).exists());
        let command = error.split_once("Run: ").unwrap().1.lines().next().unwrap();
        assert!(command.contains(label));
        let manual = || {
            let env = cmd(&f, &[]);
            Command::new("/bin/sh")
                .env_clear()
                .envs(env.get_envs().filter_map(|(k, v)| v.map(|v| (k, v))))
                .args(["-c", command])
                .status()
                .unwrap()
                .success()
        };
        if !MAC {
            assert!(link.is_symlink());
            fs::remove_file(&link).unwrap();
            symlink("../other.timer", &link).unwrap();
            let foreign = reject(&mut live(&f, &["rollback"]));
            assert!(foreign.contains("foreign timer link") && !foreign.contains("Run: "));
            if missing.contains(&"timer") {
                assert!(!manual());
                assert!(f.root().join("host").join(label).exists());
            }
            assert_eq!(fs::read_link(&link).unwrap(), Path::new("../other.timer"));
            fs::remove_file(&link).unwrap();
            symlink(dir.join(format!("{label}.timer")), &link).unwrap();
        }
        assert!(manual());
        assert!(!link.is_symlink());
        apply(&f, "rollback");
        removed(&f, &plan);
    }
}

#[test]
fn installation_health_drift_and_removal() {
    let f = fixture();
    let before = f.durable();
    let plan = ok(&mut live(&f, &["install"]));
    assert_eq!(plan["backend"], BACKEND);
    assert_eq!(plan["registrations"].as_object().unwrap().len(), 2);
    if !MAC {
        assert!(plan["warnings"]["workspace"].to_string().contains("logout"));
    }
    assert_eq!(before, f.durable());
    assert!(!f.root().join("mutations").exists());
    let paths = files(&plan);
    assert_eq!(paths.len(), if MAC { 2 } else { 4 });
    let target = f.root().canonicalize().unwrap().join(if MAC {
        "home/Library/LaunchAgents"
    } else {
        "home/custom/systemd/user"
    });
    assert!(paths.iter().all(|p| p.starts_with(&target) && !p.exists()));
    apply(&f, "install");
    let labels: Vec<_> = plan["units"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["label"].as_str().unwrap())
        .collect();
    assert_eq!(
        f.read("mutations"),
        format!("add {}\nadd {}\n", labels[0], labels[1])
    );
    for path in &paths {
        assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o022, 0);
        assert!(!fs::read(path).unwrap().is_empty());
    }
    let inventory = f.json(SCHEDULER);
    assert_eq!(inventory["backend"], BACKEND);
    assert!(inventory.get("health").is_none() && inventory.get("failActivation").is_none());
    ok(&mut live(&f, &["run", "explicit"]));
    assert_ne!(
        ok(&mut live(&f, &["status"]))["confirmed"]["explicit"],
        "healthy"
    );
    ok(&mut live(&f, &["exec", "explicit"]));
    assert_eq!(
        ok(&mut live(&f, &["doctor"]))["confirmed"]["explicit"],
        "healthy"
    );
    let moved = f.root().join("moved");
    fs::copy(AJOB, &moved).unwrap();
    let original = live(&f, &["status"]);
    let report = ok(Command::new(&moved)
        .env_clear()
        .envs(
            original
                .get_envs()
                .filter_map(|(key, value)| value.map(|value| (key, value))),
        )
        .args(original.get_args()));
    assert!(report["drift"]["explicit"].is_string());
    assert!(report["drift"]["guard"].is_string());
    let file = paths
        .iter()
        .find(|p| p.to_string_lossy().contains(labels[0]))
        .unwrap();
    let original = fs::read(file).unwrap();
    let loaded = f.root().join("host").join(labels[0]);
    let check = || {
        let out = live(&f, &["doctor"]).output().unwrap();
        assert!(!out.status.success());
        assert!(output(out)["drift"]["explicit"].is_string());
        assert!(ok(&mut live(&f, &["status"]))["drift"]["explicit"].is_string());
    };
    fs::write(file, "foreign").unwrap();
    check();
    reject(&mut live(&f, &["rollback"]));
    assert_eq!(fs::read_to_string(file).unwrap(), "foreign");
    fs::remove_file(file).unwrap();
    check();
    fs::write(file, original).unwrap();
    let preview = ok(&mut live(&f, &["rollback"]));
    fs::remove_file(&loaded).unwrap();
    check();
    assert!(!loaded.exists());
    let stale = reject(&mut live(
        &f,
        &[
            "rollback",
            "--confirm",
            preview["fingerprint"].as_str().unwrap(),
        ],
    ));
    assert!(stale.contains("stale confirmation"));
    assert!(file.exists());
    let restore = apply(&f, "rollback");
    assert_eq!(restore["retire"].as_array().unwrap().len(), 2);
    removed(&f, &plan);
}

#[test]
fn live_rejects_foreign_files_links_loaded_labels_and_stale_observations() {
    let f = fixture();
    let plan = ok(&mut live(&f, &["start"]));
    let file = files(&plan).pop().unwrap();
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let before = f.durable();
    fs::write(&file, "unowned").unwrap();
    let confirm = || {
        reject(&mut live(
            &f,
            &["start", "--confirm", plan["fingerprint"].as_str().unwrap()],
        ))
    };
    assert!(confirm().contains("foreign"));
    assert_eq!(fs::read_to_string(&file).unwrap(), "unowned");
    fs::remove_file(&file).unwrap();
    symlink(f.root().join(JOBS), &file).unwrap();
    assert!(confirm().contains("symlink"));
    assert!(file.is_symlink());
    fs::remove_file(file).unwrap();
    let label = plan["units"][0]["label"].as_str().unwrap();
    let foreign = f.root().join("host").join(label);
    fs::write(&foreign, "owner").unwrap();
    assert!(confirm().contains("foreign"));
    assert_eq!(fs::read_to_string(foreign).unwrap(), "owner");
    assert_eq!(before, f.durable());
    assert!(!f.root().join("mutations").exists());
}

#[test]
fn activation_failure_and_interrupted_removal_resume_without_an_early_run() {
    for stuck in [false, true] {
        let f = fixture();
        let plan = ok(&mut live(&f, &["start"]));
        f.write("fire", "");
        f.write("fail", "");
        if stuck {
            f.write("stuck", "");
        }
        let message = reject(&mut live(
            &f,
            &["start", "--confirm", plan["fingerprint"].as_str().unwrap()],
        ));
        assert!(
            message.contains("registration rejected") && message.contains("42"),
            "{message}"
        );
        assert!(!f.root().join(SCHEDULER).exists());
        let start = std::time::Instant::now();
        while !f.root().join("fired").exists() {
            assert!(start.elapsed().as_secs() < 5);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_ne!(f.read("fired").trim(), "0");
        assert!(!f.root().join("marker").exists());
        if stuck {
            assert!(message.contains("removal rejected") && message.contains("43"));
            assert_eq!(f.json(JOURNAL)[0]["applied"], false);
            reject(&mut live(&f, &["start"]));
            reject(&mut live(&f, &["run", "explicit"]));
            // There is nothing to report yet, so the error carries the way out.
            for command in ["status", "doctor"] {
                let json = reject(&mut live(&f, &[command]));
                assert_eq!(
                    json,
                    format!("ajob: {command}: missing scheduler inventory\n")
                );
                let shown = reject(&mut human(&live(&f, &[command])));
                let root = f.root().display().to_string();
                let next = format!(" --scheduler {BACKEND} --live rollback`");
                assert!(shown.contains("`ajob --workspace "), "{shown}");
                assert!(shown.contains(&root) && shown.contains(&next), "{shown}");
            }
            fs::remove_file(f.root().join("stuck")).unwrap();
            apply(&f, "rollback");
        }
        removed(&f, &plan);
    }
}

#[test]
fn live_removal_timeout_keeps_recoverable_ownership() {
    let f = fixture();
    let plan = apply(&f, "install");
    let rollback = ok(&mut live(&f, &["rollback"]));
    f.write("slow", "");
    let start = std::time::Instant::now();
    let message = reject(&mut live(
        &f,
        &[
            "rollback",
            "--confirm",
            rollback["fingerprint"].as_str().unwrap(),
        ],
    ));
    assert!(start.elapsed().as_secs() < 15);
    assert!(
        message.contains("timed out") && message.contains("waiting for exit"),
        "{message}"
    );
    assert_eq!(f.json(JOURNAL)[0]["applied"], false);
    assert_eq!(f.json(SCHEDULER)["units"], plan["units"]);
    reject(&mut live(&f, &["exec", "explicit"]));
    fs::remove_file(f.root().join("slow")).unwrap();
    apply(&f, "rollback");
    removed(&f, &plan);
}

#[test]
fn incompatible_modes_and_ownership_never_reach_the_host() {
    let f = fixture();
    let other = if MAC { "systemd" } else { "launchd" };
    let before = f.durable();
    reject(&mut cmd(&f, &["--live", "--scheduler", other, "install"]));
    reject(&mut live(&f, IMPORT));
    assert_eq!(before, f.durable());
    f.put(SCHEDULER, json!({"units":[]}));
    ok(&mut cmd(&f, &["install"]));
    reject(&mut live(&f, &["next", "explicit", "--after", "0"]));
    reject(&mut live(&f, &["install"]));
    for extra in [
        json!({"failActivation":null}),
        json!({"health":{}}),
        json!({"backend":other}),
    ] {
        let mut inventory = json!({"units":[],"backend":BACKEND});
        inventory
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        f.put(SCHEDULER, inventory);
        let before = f.durable();
        reject(&mut live(&f, &["install"]));
        assert_eq!(before, f.durable());
    }
    let mut foreign = Fixture::new().json(SCHEDULER);
    foreign["backend"] = json!(BACKEND);
    f.put(SCHEDULER, foreign);
    reject(&mut live(&f, &["install"]));
    f.put(SCHEDULER, json!({"units":[],"backend":BACKEND}));
    let before = f.durable();
    for args in [
        &["status"][..],
        &["install", "--confirm", "stale"],
        &["rollback"],
    ] {
        reject(&mut cmd(&f, args));
    }
    reject(&mut live(&f, IMPORT));
    assert_eq!(before, f.durable());
    f.write(
        JOBS,
        &format!("{}externalLabel = 'org.example.legacy'\n", f.read(JOBS)),
    );
    let before = f.durable();
    reject(&mut live(&f, &["install"]));
    assert_eq!(before, f.durable());
    assert!(!f.root().join("trace").exists());
}

#[test]
fn stacked_install_reuses_guard_and_restores_exact_inventory() {
    let f = fixture();
    let jobs = f.read(JOBS);
    f.write(
        JOBS,
        &format!(
            "{jobs}{}",
            jobs.trim_start_matches("schema = 2")
                .replace("explicit", "other")
        ),
    );
    let plan = ok(&mut live(&f, &["install", "--id", "explicit"]));
    ok(&mut live(
        &f,
        &[
            "install",
            "--id",
            "explicit",
            "--confirm",
            plan["fingerprint"].as_str().unwrap(),
        ],
    ));
    let previous = f.read(SCHEDULER);
    f.write("stacking", "");
    let second = apply(&f, "start");
    assert_eq!(second["units"].as_array().unwrap().len(), 1);
    assert_eq!(second["units"][0]["id"], "other");
    apply(&f, "rollback");
    assert_eq!(f.read(SCHEDULER), previous);
    assert!(files(&second).iter().all(|p| !p.exists()));
    assert!(files(&plan).iter().all(|p| p.exists()));
    apply(&f, "rollback");
    removed(&f, &plan);
}

#[test]
fn repeated_diagnosis_only_queries_the_host() {
    let f = fixture();
    let preview = ok(&mut live(&f, &["install"]));
    let fingerprint = preview["fingerprint"].as_str().unwrap();
    ok(&mut live(&f, &["install", "--confirm", fingerprint]));
    let registrations = || {
        let mut names: Vec<_> = fs::read_dir(f.root().join("host"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let evidence = || {
        (
            f.durable(),
            f.read("mutations"),
            registrations(),
            fs::read(f.root().join("marker")).ok(),
        )
    };
    for state in ["unknown", "verified"] {
        if state == "verified" {
            ok(&mut live(&f, &["exec", "explicit"]));
        }
        let before = evidence();
        for command in ["status", "doctor", "status", "doctor"] {
            let out = live(&f, &[command, "--diagnose"]).output().unwrap();
            let found = &output(out)["diagnosis"]["explicit"];
            assert_eq!(found["inventory"], "aligned");
            assert_eq!(found["verification"]["state"], state);
        }
        assert_eq!(evidence(), before);
    }

    // The host lost the timer. The receipt still proves only the past run.
    for name in registrations() {
        fs::remove_file(f.root().join("host").join(name)).unwrap();
    }
    let report = ok(&mut live(&f, &["status", "--diagnose"]));
    assert_eq!(report["drift"]["explicit"], "registration not loaded");
    let found = &report["diagnosis"]["explicit"];
    assert_eq!(found["inventory"], "drift");
    assert_eq!(found["verification"]["state"], "verified");
}

#[test]
fn the_mcp_server_reads_its_own_workspace_when_the_path_is_swapped_and_restored() {
    let f = fixture();
    apply(&f, "install");
    let mut server = mcp::Session::open(&f, &mut cmd(&f, &["mcp"]));
    let own = server.call("ajob_status", json!({}));

    // Another workspace, with the same registrations but a changed declaration.
    let away = tempfile::tempdir().unwrap();
    let away = away.path().canonicalize().unwrap();
    let (other, saved) = (away.join("other"), away.join("saved"));
    let root = f.root().canonicalize().unwrap();
    for name in walk(&root, &root) {
        let to = other.join(&name);
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        fs::copy(root.join(&name), to).unwrap();
    }
    let jobs = f.read(JOBS).replace("echo ran", "echo changed");
    fs::write(other.join(JOBS), jobs).unwrap();
    // Its manager puts the first workspace back before it answers, so the path
    // is right again when the call ends.
    for name in ["launchctl", "systemctl"] {
        let script = format!(
            "#!/bin/sh\n/bin/mv '{root}' '{other}'\n/bin/mv '{saved}' '{root}'\n\
             exec '{root}/bin/{name}' \"$@\"\n",
            root = root.display(),
            other = other.display(),
            saved = saved.display(),
        );
        fs::write(other.join("bin").join(name), script).unwrap();
    }

    let holder = f.hold_workspace();
    server.send_call("ajob_status", json!({}));
    std::thread::sleep(std::time::Duration::from_millis(500));
    fs::rename(&root, &saved).unwrap();
    fs::rename(&other, &root).unwrap();
    drop(holder);
    let found = server.data();
    assert!(!saved.exists() && other.exists());
    for field in ["mode", "drift", "confirmed"] {
        assert_eq!(found[field], own[field]);
    }
    server.close();
}

/// The console panel stops `ajob jobs` after 4 seconds, but not its query.
#[test]
fn jobs_ends_a_slow_query_before_its_caller_gives_up() {
    let f = fixture();
    apply(&f, "install");
    assert_eq!(
        ok(&mut cmd(&f, &["jobs"]))["jobs"][0]["inventory"],
        "aligned"
    );
    for name in ["launchctl", "systemctl"] {
        let script = "#!/bin/sh\necho $$ > \"$ROOT/query\"\nexec /bin/sleep 30\n";
        fs::write(f.root().join("bin").join(name), script).unwrap();
    }
    let start = std::time::Instant::now();
    let out = cmd(&f, &["jobs"]).output().unwrap();
    assert!(!out.status.success());
    assert!(start.elapsed().as_millis() < 3900, "{:?}", start.elapsed());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Cannot read"));
    let query = f.read("query").trim().parse().unwrap();
    // SAFETY: signal 0 only asks whether the process exists.
    assert_eq!(unsafe { libc::kill(query, 0) }, -1);
}

#[test]
fn a_relative_path_entry_never_runs_a_program_of_the_workspace() {
    let f = fixture();
    apply(&f, "install");
    fs::create_dir(f.root().join("decoy")).unwrap();
    // An empty entry means the current directory.
    for dir in ["", "decoy"] {
        for name in ["launchctl", "systemctl"] {
            let script = f.root().join(dir).join(name);
            fs::write(&script, "#!/bin/sh\n: > \"$ROOT/decoy-ran\"\n").unwrap();
            fs::set_permissions(script, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
    let bin = f.root().canonicalize().unwrap().join("bin");
    // A program that cannot run does not end the search. Root may run any
    // executable, so the interpreter is missing as well.
    let broken = bin.with_file_name("broken");
    fs::create_dir(&broken).unwrap();
    for name in ["launchctl", "systemctl"] {
        fs::write(broken.join(name), "#!/missing\n").unwrap();
        fs::set_permissions(broken.join(name), fs::Permissions::from_mode(0o410)).unwrap();
    }
    let path = format!(":decoy:./decoy:{}:{}", broken.display(), bin.display());
    let inside = |mut c: Command, path: &str| {
        c.current_dir(f.root()).env("PATH", path);
        c
    };
    let status = ok(&mut inside(live(&f, &["status"]), &path));
    assert_eq!(status["drift"], json!({}));
    let reason = ok(&mut inside(live(&f, &["status"]), "decoy"))["drift"]["explicit"].clone();
    let reason = reason.as_str().unwrap();
    assert!(
        reason.contains("PATH has no absolute directory"),
        "{reason}"
    );

    // The server changes to the workspace by itself.
    let mut server = mcp::Session::open(&f, cmd(&f, &["mcp"]).env("PATH", &path));
    let found = server.call("ajob_status", json!({}));
    assert_eq!(found["drift"], json!({}));
    server.close();
    assert!(!f.root().join("decoy-ran").exists());
}

#[test]
fn the_mcp_server_follows_the_inventory_and_only_queries_the_manager() {
    let f = fixture();
    // No mode or scheduler is given. The inventory decides for each call.
    let mut server = mcp::Session::open(&f, &mut cmd(&f, &["mcp"]));
    f.put(SCHEDULER, json!({"units":[]}));
    let status = server.call("ajob_status", json!({}));
    assert_eq!(status["mode"], "simulated");
    assert!(!f.root().join("trace").exists());

    fs::remove_file(f.root().join(SCHEDULER)).unwrap();
    apply(&f, "install");
    let durable = f.durable();
    let mutations = f.read("mutations");
    fs::remove_file(f.root().join("trace")).unwrap();
    let status = server.call("ajob_status", json!({}));
    assert_eq!(
        status["confirmed"],
        json!({"explicit":"successful run required"})
    );
    for (tool, arguments) in [
        ("ajob_status", json!({})),
        ("ajob_next", json!({"id":"explicit"})),
        ("ajob_receipts", json!({"id":"explicit"})),
    ] {
        let result = server.call(tool, arguments);
        assert_eq!(result["mode"], "live");
        assert_eq!(result["scheduler"], BACKEND);
    }
    let queries = f.read("trace");
    assert!(!queries.is_empty());
    for query in queries.lines() {
        assert!(
            ["print ", "--user is-active ", "--user is-enabled "]
                .iter()
                .any(|allowed| query.starts_with(allowed)),
            "{query}"
        );
    }
    assert_eq!(f.durable(), durable);
    assert_eq!(f.read("mutations"), mutations);

    // The manager's own words can name anything, so they stay in `ajob doctor`.
    for name in ["launchctl", "systemctl"] {
        let script = format!("#!/bin/sh\necho \"$ROOT {SECRET}\" >&2\nexit 42\n");
        fs::write(f.root().join("bin").join(name), script).unwrap();
    }
    let status = server.call("ajob_status", json!({}));
    let reason = format!(
        "cannot check the registration, run ajob --workspace . --live --scheduler {BACKEND} \
         doctor there"
    );
    assert_eq!(status["drift"]["explicit"], reason);
    assert_eq!(status["drift"]["guard"], reason);
    server.close();
}
