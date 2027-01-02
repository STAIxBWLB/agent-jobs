use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::Path,
    process::{Command, Output, Stdio},
};
use tempfile::TempDir;

const AJOB: &str = env!("CARGO_BIN_EXE_ajob");
const JOBS: &str = ".ajob/jobs.toml";
const MARU: &str = ".maru/jobs.json";
const SCHEDULER: &str = ".ajob/scheduler.json";
const RECEIPTS: &str = ".ajob/receipts.json";
const STATE: &str = ".maru/jobs-state/sample.json";
const SECRET: &str = "fixture-secret-do-not-log";

/// Copies ajob in another process. A writable descriptor in this one could leak
/// into a child that another test starts, and then the copy is "text file busy".
fn copy_ajob(to: &Path) {
    let done = Command::new("/bin/cp").arg(AJOB).arg(to).status().unwrap();
    assert!(done.success());
}

struct Fixture(TempDir);
impl Fixture {
    fn new() -> Self {
        let f = Self(tempfile::tempdir().unwrap());
        fs::create_dir_all(f.root().join(".maru/jobs-state")).unwrap();
        fs::create_dir(f.root().join(".ajob")).unwrap();
        fs::create_dir(f.root().join("home")).unwrap();
        f.write(MARU, include_str!("../../../../tests/fixtures/jobs.json"));
        let job = &f.json(MARU)["jobs"][0];
        let hash = format!(
            "{:x}",
            Sha256::digest(
                f.root()
                    .canonicalize()
                    .unwrap()
                    .as_os_str()
                    .as_encoded_bytes()
            )
        );
        let units: Vec<_> = ["", "guard."]
            .into_iter()
            .map(|prefix| {
                json!({
                    "id":"sample", "guard":!prefix.is_empty(), "owner":"maru",
                    "label":format!("com.maru.job.{prefix}sample.{}", &hash[..8]), "active":true,
                    "contents":format!("old plist with {SECRET}"),"observed":job
                })
            })
            .collect();
        f.put(SCHEDULER, json!({"units":units}));
        f
    }
    fn root(&self) -> &Path {
        self.0.path()
    }
    fn write(&self, file: &str, text: &str) {
        fs::write(self.root().join(file), text).unwrap();
    }
    fn put(&self, file: &str, value: Value) {
        self.write(file, &value.to_string());
    }
    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.root().join(file)).unwrap()
    }
    fn json(&self, file: &str) -> Value {
        serde_json::from_str(&self.read(file)).unwrap()
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(AJOB);
        command
            .arg("--workspace")
            .arg(self.root())
            .arg("--json")
            .args(args)
            .env("HOME", self.root().canonicalize().unwrap().join("home"))
            .env("WORKSPACE_CONFIG", "inherited")
            .env("MARU_SCHEDULED_JOB_ID", "inherited")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }
    fn call(&self, args: &[&str]) -> Value {
        let out = self.command(args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        output(out)
    }
    fn reject(&self, args: &[&str]) {
        let out = self.command(args).output().unwrap();
        assert!(!out.status.success(), "{args:?}");
        check_redaction(&out);
    }
    fn apply(&self, args: &[&str]) -> Value {
        let preview = self.call(args);
        let fingerprint = preview["fingerprint"].as_str().unwrap();
        self.call(&[args, &["--confirm", fingerprint]].concat())
    }
}

fn check_redaction(out: &Output) {
    for bytes in [&out.stdout, &out.stderr] {
        assert!(!String::from_utf8_lossy(bytes).contains(SECRET));
    }
}

fn output(out: Output) -> Value {
    check_redaction(&out);
    serde_json::from_slice(&out.stdout).unwrap()
}

const IMPORT: &[&str] = &["import", "maru"];

fn standalone(command: &str) -> Fixture {
    let f = Fixture::new();
    f.put(SCHEDULER, json!({"units":[]}));
    f.write(
        JOBS,
        &format!(
            r#"schema = 2
[[jobs]]
id = "explicit"
agentId = "test"
title = "Explicit schedule"
program = {{command = "{command}"}}
schedule = {{hour = 0, minute = 0, recoveryIntervalSeconds = 60, runAtLoad = true}}
logs = {{dir = "logs"}}
"#
        ),
    );
    f
}

fn external() -> Fixture {
    let f = Fixture::new();
    let mut manifest = f.json(MARU);
    let mut job = manifest["jobs"].as_array_mut().unwrap().remove(0);
    f.put(MARU, manifest);
    job["externalLabel"] = json!("org.example.sample");
    job["externalGuard"] = json!("org.example.guard");
    let mut scheduler = f.json(SCHEDULER);
    for (i, label) in ["org.example.sample", "org.example.guard"]
        .iter()
        .enumerate()
    {
        let unit = &mut scheduler["units"][i];
        unit["owner"] = json!("external");
        unit["label"] = json!(label);
        unit["observed"] = job.clone();
    }
    f.put(SCHEDULER, scheduler);
    let jobs: ajob_core::Jobs = serde_json::from_value(json!({"schema":2,"jobs":[job]})).unwrap();
    f.write(JOBS, &toml::to_string(&jobs).unwrap());
    f
}

fn outcome(f: &Fixture, args: &[&str], expected: &str) -> Value {
    let out = f.command(args).output().unwrap();
    assert!(!out.status.success());
    let row = output(out);
    assert_eq!(row["processOutcome"], expected);
    assert!(row["child"].is_null() && row["startedAt"].is_null() && row["exitCode"].is_null());
    row
}

mod admission;
mod child;
mod diagnosis;
mod history;
mod install;
mod interruption;
mod jobs;
mod mcp;
mod migration;
mod output;
mod recovery;
mod rollback;
mod steps;

/// A cooperating process that holds locks until dropped, synchronized through
/// pipes, not sleeps.
struct Holder(std::process::Child);

const HOLDER_TEST: &str = "lock_holder_process";

#[test]
fn lock_holder_process() {
    use std::io::{Read, Write};
    let Some(paths) = std::env::var_os("AJOB_TEST_HOLD") else {
        return;
    };
    let _held: Vec<_> = std::env::split_paths(&paths)
        .map(|path| {
            let file = fs::File::open(path).unwrap();
            file.lock().unwrap();
            file
        })
        .collect();
    let mut out = std::io::stdout();
    out.write_all(b"locked\n").unwrap();
    out.flush().unwrap();
    let _ = std::io::stdin().read_to_end(&mut Vec::new());
}

impl Holder {
    fn start(paths: impl IntoIterator<Item = std::path::PathBuf>) -> Self {
        use std::io::Read;
        let paths = std::env::join_paths(paths).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", HOLDER_TEST, "--nocapture", "--test-threads=1"])
            .env("AJOB_TEST_HOLD", paths)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut seen = Vec::new();
        let mut byte = [0u8];
        let stdout = child.stdout.as_mut().unwrap();
        while !String::from_utf8_lossy(&seen).contains("locked\n") {
            assert_eq!(stdout.read(&mut byte).unwrap(), 1, "holder exited early");
            seen.push(byte[0]);
        }
        Holder(child)
    }
}

impl Fixture {
    /// Hold the named `.maru/jobs-state` locks like a legacy writer.
    fn hold(&self, locks: &[&str]) -> Holder {
        let paths = locks.iter().map(|l| {
            let path = self.root().join(format!(".maru/jobs-state/{l}.lock"));
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .unwrap();
            path
        });
        Holder::start(paths)
    }

    /// Hold the workspace like another ajob process.
    fn hold_workspace(&self) -> Holder {
        Holder::start([self.root().to_path_buf()])
    }

    fn lock_files(&self) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(self.root().join(".maru/jobs-state"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.ends_with(".lock"))
            .collect();
        names.sort();
        names
    }

    /// Every durable file a confirmed change or rollback could touch.
    fn durable(&self) -> Vec<(String, Option<String>)> {
        let mut names = vec![
            MARU.to_owned(),
            JOBS.to_owned(),
            SCHEDULER.to_owned(),
            ".ajob/state.json".to_owned(),
            ".ajob/recovery.json".to_owned(),
            RECEIPTS.to_owned(),
        ];
        for entry in walk(self.root(), &self.root().join(".maru/jobs-state")) {
            if !entry.ends_with(".lock") {
                names.push(entry);
            }
        }
        names
            .into_iter()
            .map(|n| {
                let text = fs::read_to_string(self.root().join(&n)).ok();
                (n, text)
            })
            .collect()
    }
}

fn walk(root: &Path, dir: &Path) -> Vec<String> {
    let mut out = vec![];
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(walk(root, &path));
        } else {
            let rel = path.strip_prefix(root).unwrap();
            out.push(rel.to_string_lossy().into_owned());
        }
    }
    out.sort();
    out
}

impl Drop for Holder {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let _ = self.0.wait();
    }
}

/// Add a second enabled legacy job with its Maru registrations.
fn two_jobs() -> Fixture {
    let f = Fixture::new();
    let mut manifest = f.json(MARU);
    let mut other = manifest["jobs"][0].clone();
    other["id"] = json!("other");
    manifest["jobs"].as_array_mut().unwrap().push(other.clone());
    f.put(MARU, manifest);
    let mut scheduler = f.json(SCHEDULER);
    let units = scheduler["units"].as_array_mut().unwrap();
    let extra: Vec<_> = units
        .iter()
        .map(|u| {
            let mut u = u.clone();
            u["id"] = json!("other");
            u["label"] = json!(u["label"].as_str().unwrap().replace("sample", "other"));
            u["observed"] = other.clone();
            u
        })
        .collect();
    units.extend(extra);
    f.put(SCHEDULER, scheduler);
    f
}

#[cfg(unix)]
mod limits;
mod timers;

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod launcher;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod live;
