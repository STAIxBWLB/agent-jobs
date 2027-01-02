//! The user service and timer form a single registration.
use crate::host;
use ajob_core::{Backend, Host, Job, Mode, Observation, Unit, digest};
use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};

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

pub fn render(program: &Path, root: &Path, job: Option<&Job>, live: bool) -> Result<Unit> {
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
    let live_flag = if live { " --live" } else { "" };
    let service = format!(
        "[Service]\nType=oneshot\nExecStart=:{} --workspace {} --scheduler systemd{live_flag} {action}\n",
        argument(program)?,
        argument(root)?
    );
    let mut unit = Unit::replacement(id, label, service, job)?;
    unit.timer = Some(timer);
    Ok(unit)
}

/// The object of a unit on the bus. Only ASCII letters and digits stand for
/// themselves. A label never starts with a digit, which would be escaped too.
fn object(unit: &str) -> String {
    let mut path = String::from("/org/freedesktop/systemd1/unit/");
    for byte in unit.bytes() {
        if byte.is_ascii_alphanumeric() {
            path.push(byte.into());
        } else {
            path.push_str(&format!("_{byte:02x}"));
        }
    }
    path
}

/// Unix seconds from `busctl get-property`, such as `t 1800000000000000`. It is
/// 0 without a calendar and the largest number while the timer does not wait.
fn elapse(printed: &str) -> Option<u64> {
    let at = printed.trim().strip_prefix("t ")?.parse::<u64>().ok()?;
    (at != 0 && at != u64::MAX).then_some(at / 1_000_000)
}

pub struct Systemd;

fn directory() -> Result<PathBuf> {
    let config = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => host::home()?.join(".config"),
    };
    Ok(config.join("systemd/user"))
}

impl Host for Systemd {
    fn backend(&self) -> Backend {
        Backend::Systemd
    }

    fn warning(&self) -> Option<String> {
        // No change to lingering. An unavailable marker also warrants a warning.
        let linger = std::env::var("USER").ok().is_some_and(|user| {
            !user.contains('/') && Path::new("/var/lib/systemd/linger").join(user).is_file()
        });
        (!linger).then(|| "Lingering not detected. User timers may stop at logout.".into())
    }

    fn observe(&self, unit: &Unit) -> Result<Observation> {
        ensure!(unit.timer.is_some(), "missing timer in systemd inventory");
        let dir = directory()?;
        let files = host::files(&dir, unit)?;
        let timer = format!("{}.timer", unit.label);
        let wants = dir.join("timers.target.wants");
        let link = wants.join(&timer);
        ensure!(!wants.is_symlink(), "refusing symlink {}", wants.display());
        let linked = match link.symlink_metadata() {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };
        if linked {
            ensure!(
                link.read_link()
                    .is_ok_and(|p| p == dir.join(&timer) || p == Path::new("..").join(&timer)),
                "foreign timer link {}",
                link.display()
            );
        }
        let service = format!("{}.service", unit.label);
        if files[&dir.join(&service)].is_none() {
            ensure!(
                !host::call("systemctl", &["--user", "is-active", &service], &[3, 4])?
                    && !host::call("systemctl", &["--user", "is-enabled", &service], &[1, 4])?,
                "foreign service {service}"
            );
        }
        // A dangling wants link still blocks installation and automatic removal.
        let enabled = host::call("systemctl", &["--user", "is-enabled", &timer], &[1, 4])?
            || (linked && files.values().any(Option::is_none));
        let active = host::call("systemctl", &["--user", "is-active", &timer], &[3, 4])?;
        Ok(Observation {
            files,
            enabled,
            active,
        })
    }

    fn next_fire(&self, unit: &Unit) -> Result<Option<u64>> {
        // `systemctl show` formats the time for people, in the local zone.
        let printed = host::read(
            "busctl",
            &[
                "--user",
                "get-property",
                "org.freedesktop.systemd1",
                &object(&format!("{}.timer", unit.label)),
                "org.freedesktop.systemd1.Timer",
                "NextElapseUSecRealtime",
            ],
        )
        .with_context(|| format!("cannot ask systemd when {} fires", unit.id))?;
        let at = elapse(&printed).with_context(|| {
            format!(
                "systemd names no next fire for {}. Its service may be running. Check doctor, then retry later.",
                unit.id
            )
        })?;
        Ok(Some(at))
    }

    fn register(&self, unit: &Unit) -> Result<()> {
        let before = self.observe(unit)?;
        ensure!(
            before.absent(),
            "foreign systemd registration {}",
            unit.label
        );
        let dir = directory()?;
        let timer = format!("{}.timer", unit.label);
        host::write(&dir.join(format!("{}.service", unit.label)), &unit.contents)?;
        host::write(&dir.join(&timer), unit.timer.as_ref().unwrap())?;
        host::call("systemctl", &["--user", "daemon-reload"], &[])?;
        host::call("systemctl", &["--user", "enable", "--now", &timer], &[])?;
        Ok(())
    }

    fn removal_guidance(&self, unit: &Unit, observed: &Observation) -> String {
        let timer = format!("{}.timer", unit.label);
        if observed
            .files
            .iter()
            .any(|(p, v)| p.ends_with(&timer) && v.is_some())
        {
            return format!("systemctl --user disable --now {timer}");
        }
        // disable can fail before unlinking when the timer file has vanished.
        let stop = if observed.active {
            format!("systemctl --user stop {timer} && ")
        } else {
            String::new()
        };
        // Recheck the destination when the operator follows the guidance.
        format!(
            r#"(dir="${{XDG_CONFIG_HOME:-$HOME/.config}}/systemd/user" && link="$dir/timers.target.wants/{timer}" && if [ -L "$link" ]; then [ "$(readlink -m "$link")" = "$dir/{timer}" ] && unlink "$link"; fi) && {stop}systemctl --user daemon-reload"#
        )
    }

    fn remove(&self, unit: &Unit) -> Result<()> {
        let before = self.observe(unit)?;
        before.check_removal(unit, self)?;
        let dir = directory()?;
        let timer = format!("{}.timer", unit.label);
        if before.active || before.enabled {
            host::call("systemctl", &["--user", "disable", "--now", &timer], &[])?;
            let after = self.observe(unit)?;
            ensure!(
                !after.enabled && !after.active,
                "timer {timer} is still registered"
            );
        }
        host::delete(&dir.join(&timer), unit.timer.as_ref().unwrap())?;
        host::delete(&dir.join(format!("{}.service", unit.label)), &unit.contents)?;
        // Also reload when a previous attempt stopped just after file removal.
        host::call("systemctl", &["--user", "daemon-reload"], &[])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_next_fire_is_read_from_the_bus() {
        assert_eq!(
            object("ajob-0a-my_job.timer"),
            "/org/freedesktop/systemd1/unit/ajob_2d0a_2dmy_5fjob_2etimer"
        );
        assert_eq!(elapse("t 1800000000999999\n"), Some(1_800_000_000));
        let never = format!("t {}\n", u64::MAX);
        for none in ["", "t 0\n", &never, "s \"1800000000\"\n", "1800000000"] {
            assert_eq!(elapse(none), None, "{none:?}");
        }
    }
}
