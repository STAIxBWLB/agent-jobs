//! The human view of `status` and `doctor`, and the `ajob: ` error lines.
use ajob_core::{Diagnosis, Inventory, Report as Health, Verified};
use staix_cli_output::{
    ColorEnv, Counts, ErrorOptions, KvOptions, MarkerName, Report, ReportOptions, Role, Span,
    TableCell, TableOptions, ascii_markers, error_spans, paint, resolve_color, stream_env,
    stream_width,
};
use std::{
    io::{IsTerminal, stderr, stdout},
    path::Path,
};

#[derive(clap::ValueEnum, Clone, Copy)]
pub enum Color {
    Auto,
    Always,
    Never,
}

impl Color {
    /// The `--color` value of a command line that did not parse.
    pub fn requested(args: &[std::ffi::OsString]) -> Self {
        let value = args.iter().enumerate().rev().find_map(|(i, arg)| {
            let arg = arg.to_str()?;
            match arg.strip_prefix("--color=") {
                Some(value) => Some(value),
                None if arg == "--color" => args.get(i + 1)?.to_str(),
                None => None,
            }
        });
        value
            .and_then(|value| clap::ValueEnum::from_str(value, false).ok())
            .unwrap_or(Color::Auto)
    }
    fn enabled(self, env: &ColorEnv) -> bool {
        let flag = match self {
            Color::Auto => "auto",
            Color::Always => "always",
            Color::Never => "never",
        };
        resolve_color(Some(flag), env, "ajob").unwrap_or(false)
    }
}

fn variable(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn terminal_columns() -> Option<usize> {
    let mut size = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: the call writes only to `size`, which outlives it.
    let done = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) };
    (done == 0).then_some(size.ws_col.into())
}

/// How the report was requested, repeated in the commands it suggests.
pub struct Invocation<'a> {
    pub workspace: &'a Path,
    pub scheduler: &'static str,
    pub live: bool,
    pub doctor: bool,
}

impl Invocation<'_> {
    /// A complete command, or nothing when the path cannot be written as text.
    fn command(&self, action: &str) -> Option<String> {
        let live = if self.live { " --live" } else { "" };
        Some(format!(
            "ajob --workspace {} --scheduler {}{live} {action}",
            quote(self.workspace.to_str()?),
            self.scheduler
        ))
    }
}

fn quote(text: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+:@%,=".contains(c);
    if !text.is_empty() && text.chars().all(plain) {
        return text.into();
    }
    format!("'{}'", text.replace('\'', r"'\''"))
}

fn ago(seconds: u64) -> String {
    match seconds {
        0..3600 => format!("{}m ago", seconds / 60),
        3600..172_800 => format!("{}h ago", seconds / 3600),
        _ => format!("{}d ago", seconds / 86400),
    }
}

/// The due fire and what its receipt proves, when it is not verified.
fn fire_problem(found: &Diagnosis, now: u64) -> Option<(MarkerName, String)> {
    let due = found.fire.due_at?;
    let marker = match found.verification.state {
        Verified::Verified => return None,
        Verified::Failed => MarkerName::Warn,
        Verified::Unknown => MarkerName::Unknown,
    };
    // The JSON spelling, so both views name an outcome the same way.
    let outcome = serde_json::to_value(&found.fire)
        .ok()
        .and_then(|fire| fire["outcome"].as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".into());
    let reason = found.verification.reason;
    let when = ago(now.saturating_sub(due));
    Some((
        marker,
        format!("fire due {when}, outcome {outcome}: {reason}"),
    ))
}

struct Row {
    marker: MarkerName,
    state: &'static str,
    detail: String,
    next: Option<String>,
}

fn row(health: &Health, id: &str, found: &Diagnosis, call: &Invocation, now: u64) -> Row {
    let blocked = health.drift.contains_key("workspace");
    let next = |action: String| (!blocked).then(|| call.command(&action)).flatten();
    let row = |marker, state, detail: &str, next| Row {
        marker,
        state,
        detail: detail.into(),
        next,
    };
    if let Some(reason) = health.drift.get(id) {
        // Only this reason means that a declared job was never installed.
        if found.inventory == Inventory::Unregistered
            && reason == "missing, duplicate or mismatched unit"
        {
            let install = next(format!("install --id {id}"));
            return row(MarkerName::Fail, "failed", "not registered", install);
        }
        return row(MarkerName::Fail, "failed", reason, None);
    }
    if let Some(reason) = health.deferred.get(id) {
        let import = (*reason == "awaiting import")
            .then(|| next(format!("import maru --id {id}")))
            .flatten();
        return row(MarkerName::Pending, "deferred", reason, import);
    }
    match health.confirmed.get(id) {
        Some(&"healthy") => match fire_problem(found, now) {
            Some((marker @ MarkerName::Warn, detail)) => row(marker, "warning", &detail, None),
            Some((marker, detail)) => row(marker, "unknown", &detail, None),
            None => row(MarkerName::Ok, "healthy", found.verification.reason, None),
        },
        Some(reason) => row(MarkerName::Fail, "failed", reason, None),
        None => row(MarkerName::Unknown, "unknown", "not reported", None),
    }
}

/// `health` must come from `Workspace::diagnose`.
fn build(
    health: &Health,
    call: &Invocation,
    now: u64,
    columns: Option<usize>,
    ascii: bool,
) -> Result<Report, String> {
    let empty = Default::default();
    let diagnosis = health.diagnosis.as_ref().unwrap_or(&empty);
    let rows: Vec<_> = diagnosis
        .iter()
        .map(|(id, found)| (id, found, row(health, id, found, call, now)))
        .collect();
    // Drift of the workspace itself or its guard belongs to no job.
    let shared: Vec<_> = health
        .drift
        .iter()
        .filter(|(id, _)| !diagnosis.contains_key(*id))
        .collect();

    let mut out = Report::new(columns, ascii, ReportOptions::default());
    let mode = if call.live { "live" } else { "simulation" };
    let name = if call.doctor { "Doctor" } else { "Status" };
    out.header("ajob", name, Some(&format!("{} {mode}", call.scheduler)));
    let path = call.workspace.to_string_lossy();
    out.kv(&[("Workspace", path)], 2, &KvOptions::default());

    let mut problems: Vec<_> = rows
        .iter()
        .filter(|(_, _, row)| {
            row.next.is_some() || !matches!(row.marker, MarkerName::Ok | MarkerName::Pending)
        })
        .collect();
    // Worst first, then by job ID.
    problems.sort_by_key(|(_, _, row)| match row.marker {
        MarkerName::Fail => 0,
        MarkerName::Warn => 1,
        MarkerName::Unknown => 2,
        _ => 3,
    });
    if !shared.is_empty() || !problems.is_empty() {
        out.section(
            "Attention",
            Some(&(shared.len() + problems.len()).to_string()),
        );
    }
    for (id, reason) in &shared {
        out.bullet(MarkerName::Fail, &format!("{id}: {reason}"), false);
        if *id == "workspace"
            && let Some(command) = call.command("rollback")
        {
            out.next(&command);
        }
    }
    for (id, found, row) in problems {
        out.bullet(row.marker, &format!("{id}: {}", row.detail), false);
        if row.marker == MarkerName::Fail
            && let Some((marker, detail)) = fire_problem(found, now)
        {
            out.bullet(marker, &detail, true);
        }
        if let Some(command) = &row.next {
            out.next(command);
        }
    }

    out.section("Jobs", Some(&rows.len().to_string()));
    if rows.is_empty() {
        out.note("No jobs declared.", None);
    } else {
        let cells: Vec<Vec<TableCell>> = rows
            .iter()
            .map(|(id, found, row)| {
                let role = match row.marker {
                    MarkerName::Ok => Role::Success,
                    MarkerName::Fail => Role::Error,
                    MarkerName::Warn => Role::Warning,
                    _ => Role::Hint,
                };
                let due = found.fire.due_at;
                vec![
                    id.as_str().into(),
                    Span::role(row.state, role).into(),
                    due.map_or(String::new(), |at| ago(now.saturating_sub(at)))
                        .into(),
                    row.detail.clone().into(),
                ]
            })
            .collect();
        let head = ["job", "state", "due", "detail"];
        out.table(&head, &cells, None, &TableOptions::default())?;
    }
    if call.doctor {
        let count = |marker| rows.iter().filter(|(_, _, r)| r.marker == marker).count() as i64;
        out.summary(&Counts {
            failed: shared.len() as i64 + count(MarkerName::Fail),
            warnings: count(MarkerName::Warn),
            unknown: count(MarkerName::Unknown),
            ok: count(MarkerName::Ok),
        });
    }
    Ok(out)
}

pub fn print(health: &Health, call: &Invocation, color: Color) -> anyhow::Result<()> {
    let tty = stdout().is_terminal();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let columns = stream_width(tty, terminal_columns(), variable);
    let lines = build(health, call, now, columns, ascii_markers(variable, false))
        .and_then(|report| report.render(color.enabled(&stream_env(tty, variable))))
        .map_err(|why| anyhow::anyhow!("cannot format the report, retry with --json: {why}"))?;
    println!("{}", lines.join("\n"));
    Ok(())
}

/// `ajob: <what>: <why>` on stderr. Never wrapped, because the text can carry
/// a command to copy.
pub fn error(what: &str, why: &str, color: Color) {
    let tty = stderr().is_terminal();
    let colored = color.enabled(&stream_env(tty, variable));
    eprintln!("{}", error_text(what, why, tty, colored));
}

/// Only a terminal gets the marker, and the marker is the only colored part.
fn error_text(what: &str, why: &str, tty: bool, colored: bool) -> String {
    let options = ErrorOptions {
        next: None,
        tty,
        ascii: ascii_markers(variable, false),
    };
    let lines = error_spans("ajob", what, why, &options, None).and_then(|lines| {
        let paint = |line: &Vec<Span>| paint(line, colored, &Default::default());
        lines.iter().map(paint).collect::<Result<Vec<_>, _>>()
    });
    lines.map_or_else(|_| format!("ajob: {what}: {why}"), |lines| lines.join("\n"))
}

#[cfg(test)]
mod tests;
