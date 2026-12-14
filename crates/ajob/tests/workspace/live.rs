//! Every invocation uses an empty environment, a private home and a PATH
//! containing only these two test scripts. Neither script delegates to a manager.
use super::*;
use std::{
    os::unix::fs::{PermissionsExt, symlink},
    path::PathBuf,
};

const MAC: bool = cfg!(target_os = "macos");
const BACKEND: &str = if MAC { "launchd" } else { "systemd" };
const JOURNAL: &str = ".ajob/recovery.json";
const MANAGER: &str = r#"#!/bin/sh
set -eu
cd "$ROOT"
echo "$*" >> trace
case "$1" in
    print) [ -f "host/${2##*/}" ] || exit 113; exit 0 ;;
    bootstrap) label=${3##*/}; label=${label%.plist}; op=add ;;
    bootout) label=${2##*/}; op=remove ;;
    --user)
        case "$2" in
            is-enabled|is-active)
                case "$3" in *.service) exit 4 ;; esac
                [ -f "host/${3%.timer}" ] || exit 4
                exit 0 ;;
            daemon-reload) exit 0 ;;
            enable|disable)
                [ "$3" = --now ]
                label=${4%.timer}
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
        if [ -f stuck ]; then echo "removal rejected" >&2; exit 43; fi
        if [ -f slow ]; then echo "waiting for exit" >&2; exec /bin/sleep 30; fi
        /bin/rm -f "host/$label"
        echo "remove $label" >> mutations ;;
esac
"#;

fn fixture() -> Fixture {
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
    for name in ["launchctl", "systemctl"] {
        let script = f.root().join("bin").join(name);
        fs::write(&script, MANAGER).unwrap();
        fs::set_permissions(script, fs::Permissions::from_mode(0o700)).unwrap();
    }
    f
}

fn cmd(f: &Fixture, args: &[&str]) -> Command {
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

fn live(f: &Fixture, args: &[&str]) -> Command {
    cmd(f, &[&["--live", "--scheduler", BACKEND], args].concat())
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
