//! Render only. The serialized registration contains both files.
use ajob_core::{Job, Mode, Unit, digest};
use anyhow::{Context, Result, ensure};
use std::path::Path;

fn argument(path: &Path) -> Result<String> {
    let path = path.to_str().context("unsupported systemd path")?;
    ensure!(
        !path.chars().any(char::is_control),
        "control character in systemd path"
    );
    Ok(format!(
        "\"{}\"",
        path.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
    ))
}

fn numbers(items: &[u8], full: usize) -> String {
    if items.len() == full {
        return "*".into();
    }
    items
        .iter()
        .map(|n| format!("{n:02}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn calendar(job: &Job) -> Result<String> {
    let cal = job.schedule.calendar()?;
    let days = numbers(&cal.days, 31);
    let months = numbers(&cal.months, 12);
    let weekdays = if cal.weekdays.len() == 7 {
        String::new()
    } else {
        let names = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
        cal.weekdays
            .iter()
            .map(|&n| names[n as usize])
            .collect::<Vec<_>>()
            .join(",")
            + " "
    };
    let zone = cal.zone.map(|z| format!(" {z}")).unwrap_or_default();
    let time = format!(
        "{}:{}:00{zone}",
        numbers(&cal.hours, 24),
        numbers(&cal.minutes, 60)
    );
    let line = |week: &str, day: &str| format!("OnCalendar={week}*-{months}-{day} {time}\n");
    Ok(if cal.either_day {
        // Cron combines restricted day-of-month and weekday with OR.
        line("", &days) + &line(&weekdays, "*")
    } else {
        line(&weekdays, &days)
    })
}

pub fn render(root: &Path, job: Option<&Job>) -> Result<Unit> {
    let id = job.map_or("guard", |j| j.id.as_str());
    let label = format!(
        "ajob-{}-{id}",
        &digest(&root.to_str().context("unsupported workspace path")?)?[..16]
    );
    ensure!(
        label.len() + ".service".len() <= 255,
        "systemd unit name too long"
    );
    let mut timer = format!("[Timer]\nUnit={label}.service\n");
    let action = if let Some(job) = job {
        timer.push_str(&calendar(job)?);
        let schedule = &job.schedule;
        let interval = schedule.recovery_interval_seconds;
        let repeat = schedule.recovery_mode == Mode::Repeat && interval > 0;
        if schedule.run_at_load {
            timer.push_str("OnActiveSec=1s\n");
        } else if repeat {
            // OnUnitActiveSec has no reference point until the service first runs.
            timer.push_str(&format!("OnActiveSec={interval}s\n"));
        }
        if repeat {
            timer.push_str(&format!("OnUnitActiveSec={interval}s\n"));
        }
        format!("exec -- {id}")
    } else {
        timer.push_str("OnActiveSec=1s\nOnUnitActiveSec=60s\n");
        "tick".to_owned()
    };
    timer.push_str("AccuracySec=1s\n\n[Install]\nWantedBy=timers.target\n");
    // ':' disables environment substitution in ExecStart. Percent specifiers
    // and quoted arguments still require systemd escaping.
    let service = format!(
        "[Service]\nType=oneshot\nExecStart=:{} --workspace {} --scheduler systemd {action}\n",
        argument(&std::env::current_exe()?)?,
        argument(root)?
    );
    let mut unit = Unit::replacement(id, label, service, job)?;
    unit.timer = Some(timer);
    Ok(unit)
}
