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
mod history;
mod install;
mod interruption;
mod migration;
mod recovery;
mod rollback;
