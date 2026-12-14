//! Render the exact LaunchAgent payload for a workspace.
use crate::host;
use ajob_core::{Backend, Host, Job, Mode, Observation, Unit, digest};
use anyhow::{Result, ensure};
use serde::Serialize;
use std::path::Path;
use std::time::{Duration, Instant};

pub struct LaunchAgent;

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Plist<'a> {
    label: &'a str,
    program_arguments: Vec<&'a str>,
    working_directory: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_interval: Option<u64>,
    run_at_load: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    start_calendar_interval: Vec<Calendar>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Calendar {
    hour: u8,
    minute: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    weekday: Option<u8>,
}

pub fn render(root: &Path, job: Option<&Job>, live: bool) -> Result<Unit> {
    let exe = std::env::current_exe()?;
    let exe = exe
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("unsupported executable path"))?;
    let workspace = root
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("unsupported workspace path"))?;
    let id = job.map_or("guard", |j| &j.id);
    let label = format!("ai.staix.ajob.{id}.{}", &digest(&workspace)?[..16]);
    let mut plist = Plist {
        label: &label,
        program_arguments: vec![exe, "--workspace", workspace],
        working_directory: workspace,
        start_interval: None,
        run_at_load: job.is_none_or(|j| j.schedule.run_at_load),
        start_calendar_interval: vec![],
    };
    if live {
        plist.program_arguments.push("--live");
    }
    if let Some(job) = job {
        plist.program_arguments.push("exec");
        if live {
            plist.program_arguments.push("--");
        }
        plist.program_arguments.push(id);
        let s = &job.schedule;
        if s.recovery_mode == Mode::Repeat && s.recovery_interval_seconds > 0 {
            plist.start_interval = Some(s.recovery_interval_seconds);
        }
        anyhow::ensure!(
            s.cron.is_none() && s.time_zone.is_none(),
            "launchd requires a local hour and minute. Use --scheduler systemd for cron or timeZone"
        );
        let (Some(hour), Some(minute)) = (s.hour, s.minute) else {
            anyhow::bail!("missing launchd calendar");
        };
        if s.days_of_week.is_empty() {
            plist.start_calendar_interval.push(Calendar {
                hour,
                minute,
                weekday: None,
            });
        }
        for &day in &s.days_of_week {
            plist.start_calendar_interval.push(Calendar {
                hour,
                minute,
                weekday: Some(day),
            });
        }
    } else {
        plist.program_arguments.push("tick");
        plist.start_interval = Some(60);
    }
    let mut bytes = Vec::new();
    plist::to_writer_xml(&mut bytes, &plist)?;
    Unit::replacement(id, label, String::from_utf8(bytes)?, job)
}

fn domain() -> String {
    // SAFETY: getuid has no preconditions.
    format!("gui/{}", unsafe { libc::getuid() })
}

fn loaded(unit: &Unit) -> Result<bool> {
    // launchd returns 113 for an unknown service. Other errors fail closed.
    host::call(
        "launchctl",
        &["print", &format!("{}/{}", domain(), unit.label)],
        &[113],
    )
}

impl Host for LaunchAgent {
    fn backend(&self) -> Backend {
        Backend::Launchd
    }

    fn observe(&self, unit: &Unit) -> Result<Observation> {
        ensure!(
            unit.timer.is_none(),
            "unexpected timer in launchd inventory"
        );
        let files = host::files(&host::home()?.join("Library/LaunchAgents"), unit)?;
        let active = loaded(unit)?;
        Ok(Observation {
            files,
            active,
            enabled: active,
        })
    }

    fn register(&self, unit: &Unit) -> Result<()> {
        let before = self.observe(unit)?;
        ensure!(before.absent(), "foreign LaunchAgent {}", unit.label);
        let file = before.files.keys().next().unwrap();
        let name = file
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("invalid LaunchAgent path"))?;
        host::write(file, &unit.contents)?;
        host::call("launchctl", &["bootstrap", &domain(), name], &[])?;
        Ok(())
    }

    fn removal_guidance(&self, unit: &Unit, _: &Observation) -> String {
        format!("launchctl bootout {}/{}", domain(), unit.label)
    }

    fn remove(&self, unit: &Unit) -> Result<()> {
        let before = self.observe(unit)?;
        before.check_removal(unit, self)?;
        if before.active {
            let target = format!("{}/{}", domain(), unit.label);
            // Already gone or still stopping. Only print can confirm removal.
            host::call("launchctl", &["bootout", &target], &[3, 36, 113])?;
            let deadline = Instant::now() + Duration::from_secs(5);
            while loaded(unit)? {
                ensure!(
                    Instant::now() < deadline,
                    "launchctl bootout {target}: timed out awaiting removal"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        host::delete(before.files.keys().next().unwrap(), &unit.contents)
    }
}
