//! Render the exact LaunchAgent payload passed to the simulated scheduler.
use ajob_core::{Job, Mode, Renderer, Unit, digest};
use anyhow::Result;
use serde::Serialize;
use std::path::Path;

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

impl Renderer for LaunchAgent {
    fn render(&self, root: &Path, job: Option<&Job>) -> Result<Unit> {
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
        if let Some(job) = job {
            plist.program_arguments.extend(["exec", id]);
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
}
