use super::*;

const INSTALL: &[&str] = &["--scheduler", "systemd", "install"];

fn scheduled(schedule: &str) -> Fixture {
    let f = standalone("/usr/bin/true");
    let mut jobs = f.read(JOBS);
    let start = jobs.find("schedule = ").unwrap();
    let end = jobs.find("logs = ").unwrap();
    jobs.replace_range(start..end, &format!("schedule = {{ {schedule} }}\n"));
    f.write(JOBS, &jobs);
    f
}

#[test]
fn fixed_clock_multiple_times_in_two_zones_and_runtime_fire() {
    for (zone, expected) in [
        ("Asia/Seoul", [1767226500u64, 1767258900, 1767312900]),
        ("America/New_York", [1767276900, 1767309300, 1767363300]),
    ] {
        let f = scheduled(&format!(r#"cron = "15 9,18 * * *", timeZone = "{zone}""#));
        let before = f.durable();
        let next = f.call(&["next", "explicit", "--after", "1767225600", "--count", "3"]);
        assert_eq!(next, json!(expected));
        f.reject(&["install"]);
        assert_eq!(before, f.durable());
        f.apply(INSTALL);
        let row = f.call(&["--scheduler", "systemd", "exec", "explicit"]);
        let fire = row["scheduledFireAt"].as_u64().unwrap();
        let jobs: ajob_core::Jobs = toml::from_str(&f.read(JOBS)).unwrap();
        let runs = jobs.jobs[0].schedule.next_runs(fire - 1, 2).unwrap();
        let at = row["admittedAt"].as_u64().unwrap();
        assert_eq!(runs[0], fire);
        assert!(fire <= at && at < runs[1]);
    }
}

#[test]
fn service_and_timer_are_one_confirmed_registration() {
    let f = scheduled(r#"cron = "0-30/15 8,20 * * 1-5", timeZone = "Asia/Seoul""#);
    let before = f.durable();
    let plan = f.call(INSTALL);
    assert_eq!(plan["selected"], json!(["explicit"]));
    assert_eq!(plan["applied"], false);
    let unit = &plan["units"][0];
    let label = unit["label"].as_str().unwrap();
    let workspace = f.root().canonicalize().unwrap();
    assert_eq!(
        unit["contents"],
        format!(
            "[Service]\nType=oneshot\nExecStart=:\"{AJOB}\" --workspace \"{}\" --scheduler systemd exec -- explicit\n",
            workspace.display()
        )
    );
    assert_eq!(
        unit["timer"],
        format!(
            "[Timer]\nUnit={label}.service\nOnCalendar=Mon,Tue,Wed,Thu,Fri *-*-* 08,20:00,15,30:00 Asia/Seoul\nAccuracySec=1s\n\n[Install]\nWantedBy=timers.target\n"
        )
    );
    let guard = &plan["units"][1];
    assert!(
        guard["timer"]
            .as_str()
            .unwrap()
            .contains("OnActiveSec=1s\nOnUnitActiveSec=60s")
    );
    assert!(
        guard["contents"]
            .as_str()
            .unwrap()
            .ends_with("systemd tick\n")
    );
    assert_eq!(before, f.durable());
    let fp = plan["fingerprint"].as_str().unwrap();
    let confirm = ["--scheduler", "systemd", "install", "--confirm", fp];
    let jobs = f.read(JOBS);
    f.write(JOBS, &jobs.replace("Asia/Seoul", "UTC"));
    let changed = f.durable();
    f.reject(&confirm);
    assert_eq!(changed, f.durable());
    f.write(JOBS, &jobs);
    assert_eq!(f.call(&confirm)["applied"], true);
    let installed = f.durable();
    f.reject(&confirm);
    assert_eq!(f.apply(INSTALL)["applied"], false);
    assert_eq!(installed, f.durable());
    let mut scheduler = f.json(SCHEDULER);
    scheduler["units"][0]["timer"] = json!("drift");
    f.put(SCHEDULER, scheduler);
    f.reject(&["--scheduler", "systemd", "exec", "explicit"]);
    f.reject(&["--scheduler", "systemd", "doctor"]);
}

#[test]
fn systemd_preserves_disabled_and_repeat_and_binds_adapter() {
    let f = standalone("/usr/bin/true");
    let jobs = f.read(JOBS);
    let plan = f.call(INSTALL);
    let timer = plan["units"][0]["timer"].as_str().unwrap();
    assert!(timer.contains("OnActiveSec=1s\nOnUnitActiveSec=60s"));
    let before = f.durable();
    f.reject(&[
        "install",
        "--confirm",
        plan["fingerprint"].as_str().unwrap(),
    ]);
    assert_eq!(before, f.durable());
    f.write(JOBS, &jobs.replace("[[jobs]]", "[[jobs]]\nenabled = false"));
    let before = f.durable();
    assert_eq!(f.apply(INSTALL)["selected"], json!([]));
    assert_eq!(before, f.durable());
}

#[test]
fn invalid_schedules_are_read_only() {
    for invalid in [
        r#"cron = "0 24 * * *""#,
        r#"cron = "0 0 31 2 *""#,
        r#"cron = "*/0 1 * * *""#,
        r#"cron = "0 5-2 * * *""#,
        r#"cron = "0 1 * * 8""#,
        r#"cron = "0 1 * *""#,
        r#"hour = 2, minute = 0, timeZone = "Nowhere/Invalid""#,
        r#"hour = 2, minute = 0, cron = "0 2 * * *""#,
        r#"cron = "0 0 * * *", daysOfWeek = [1]"#,
        "hour = 0",
    ] {
        let f = scheduled(invalid);
        let before = f.durable();
        f.reject(INSTALL);
        f.reject(&["--scheduler", "systemd", "install", "--confirm", "stale"]);
        assert_eq!(before, f.durable());
    }
    let f = scheduled(r#"hour = 2, minute = 0, timeZone = "Asia/Seoul""#);
    f.reject(&["install"]);
}

#[test]
fn old_declaration_digest_and_maru_parser_stay_compatible() {
    let f = Fixture::new();
    let manifest = f.json(MARU);
    let jobs: ajob_core::Jobs = serde_json::from_value(manifest.clone()).unwrap();
    assert_eq!(
        ajob_core::digest(&jobs.jobs[0]).unwrap(),
        "76160553339054e53fe96f5ded404d2471e41006b44d2668bff219c15d10181b"
    );
    for (key, value) in [
        ("heavy", json!(false)),
        ("timeoutSeconds", Value::Null),
        ("schedule", json!({"cron":"0 2 * * *"})),
        ("schedule", json!({"hour":1,"minute":2,"timeZone":"UTC"})),
        ("program", json!({"command":"true","secretEnv":{}})),
    ] {
        let mut edited = manifest.clone();
        edited["jobs"][0][key] = value;
        f.put(MARU, edited);
        f.reject(IMPORT);
    }
}
