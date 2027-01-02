//! The human view of `status` and `doctor`, and the `ajob: ` error lines.
use ajob_core::{Diagnosis, Inventory, Outcome, Report as Health, UNFINISHED, Verified};
use staix_cli_output::{
    ColorEnv, Counts, ErrorOptions, KvOptions, MarkerName, Report, ReportOptions, Role, Span,
    TableCell, TableOptions, ascii_markers, cell_width, error_spans, paint, resolve_color,
    stream_env, stream_width, terminal_text,
};
use std::{
    collections::BTreeSet,
    io::{self, IsTerminal, Write, stderr, stdout},
    path::Path,
};

#[derive(clap::ValueEnum, Clone, Copy)]
pub enum Color {
    Auto,
    Always,
    Never,
}

/// How the report and the errors look.
#[derive(Clone, Copy)]
pub struct Style {
    pub color: Color,
    pub ascii: bool,
}

impl Style {
    /// The style of a command line that did not parse.
    pub fn requested(args: &[std::ffi::OsString]) -> Self {
        Style {
            color: Color::requested(args),
            ascii: args.iter().any(|arg| arg == "--ascii"),
        }
    }
    fn ascii(self) -> bool {
        ascii_markers(variable, self.ascii)
    }
}

impl Color {
    fn requested(args: &[std::ffi::OsString]) -> Self {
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
    /// The same decision for the help text, which clap prints to stdout.
    pub fn help(self) -> clap::ColorChoice {
        match self.enabled(&stream_env(stdout().is_terminal(), variable)) {
            true => clap::ColorChoice::Always,
            false => clap::ColorChoice::Never,
        }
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
    /// A complete command, or nothing when the path cannot be shown as it is.
    pub fn command(&self, action: &str, columns: Option<usize>) -> Option<String> {
        let live = if self.live { " --live" } else { "" };
        let path = self.workspace.to_str()?;
        // The renderer drops most control characters and a terminal expands a
        // tab, so the command would name another path.
        if path.contains(char::is_control) || terminal_text(path, false) != path {
            return None;
        }
        let workspace = option("--workspace", path);
        let scheduler = self.scheduler;
        // A path that leaves no room for the ` \` of a continued line goes last,
        // unless the ID needs that place more. The short words go between them.
        let word = workspace.strip_prefix("--workspace ").unwrap_or(&workspace);
        let path = cell_width(word);
        let id = action.rsplit(' ').next().map_or(0, cell_width);
        Some(match columns {
            Some(columns) if path + 2 > columns && path >= id => {
                format!("ajob {action} --scheduler {scheduler}{live} {workspace}")
            }
            _ => format!("ajob {workspace} --scheduler {scheduler}{live} {action}"),
        })
    }
}

fn quote(text: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+:@%,=".contains(c);
    // zsh expands a leading `=` to the path of a command.
    if !text.is_empty() && !text.starts_with('=') && text.chars().all(plain) {
        return text.into();
    }
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// A value that starts with `-` must be attached, or it reads as an option.
fn option(name: &str, value: &str) -> String {
    let separator = if value.starts_with('-') { '=' } else { ' ' };
    format!("{name}{separator}{}", quote(value))
}

/// The JSON spelling, so both views name an outcome the same way.
pub fn spelled(outcome: Option<Outcome>) -> String {
    let value = serde_json::to_value(outcome).ok();
    let name = value.as_ref().and_then(|value| value.as_str());
    name.unwrap_or("unknown").into()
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
    let outcome = spelled(found.fire.outcome);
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

fn row(
    health: &Health,
    id: &str,
    found: &Diagnosis,
    call: &Invocation,
    now: u64,
    columns: Option<usize>,
) -> Row {
    let next = |action: String| {
        // Nothing else is installed until pinned registrations have moved.
        let open = !health.unfinished && !health.guard_blocks && health.pinned.is_empty();
        open.then(|| call.command(&action, columns)).flatten()
    };
    let row = |marker, state, detail: &str, next| Row {
        marker,
        state,
        detail: detail.into(),
        next,
    };
    if let Some(reason) = health.drift.get(id) {
        // The entry of the unfinished change stands where this job's would.
        if health.unfinished && id == "workspace" && reason == UNFINISHED {
            let detail = "not checked, a change is unfinished";
            return row(MarkerName::Pending, "deferred", detail, None);
        }
        // Only this reason means that a declared job was never installed.
        if found.inventory == Inventory::Unregistered
            && reason == "missing, duplicate or mismatched unit"
        {
            if let Some(reason) = health.install_blocks.get(id) {
                let detail = format!("cannot be installed: {reason}");
                return row(MarkerName::Fail, "failed", &detail, None);
            }
            let install = next(format!("install {}", option("--id", id)));
            return row(MarkerName::Fail, "failed", "not registered", install);
        }
        return row(MarkerName::Fail, "failed", reason, None);
    }
    if let Some(reason) = health.deferred.get(id) {
        let import = (*reason == "awaiting import")
            .then(|| next(format!("import maru {}", option("--id", id))))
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

/// A next step. The library indents the continuation lines of a long command;
/// give up as much of that indent as a long argument needs.
fn suggest(out: &mut Report, command: &str, columns: Option<usize>, ascii: bool) {
    let mut step = Report::new(columns, ascii, ReportOptions::default());
    step.next(command);
    let mut lines = step.lines().to_vec();
    for line in lines.iter_mut().skip(1) {
        let width: usize = line.iter().map(|span| cell_width(&span.text)).sum();
        let over = width.saturating_sub(columns.unwrap_or(width));
        let indent = &mut line[0].text;
        indent.truncate(indent.len().saturating_sub(over));
    }
    // An indented next line separates the words, so ` \` can lose its space.
    for i in 1..lines.len() {
        let width: usize = lines[i - 1].iter().map(|s| cell_width(&s.text)).sum();
        let indented = lines[i][0].text.starts_with(' ');
        let last = lines[i - 1].last_mut();
        if let Some(span) = last.filter(|_| indented && columns.is_some_and(|c| width > c))
            && let Some(word) = span.text.strip_suffix(" \\")
        {
            span.text = format!("{word}\\");
        }
    }
    out.append(&lines);
}

/// The markers alone tell the counts apart when the words do not fit.
fn summary(out: &mut Report, counts: &Counts, columns: Option<usize>, ascii: bool) {
    let mut line = Report::new(columns, ascii, ReportOptions::default());
    line.summary(counts);
    let mut spans = line.lines().concat();
    let width: usize = spans.iter().map(|span| cell_width(&span.text)).sum();
    if columns.is_some_and(|columns| width > columns) {
        for span in spans.iter_mut().filter(|span| !span.text.trim().is_empty()) {
            let words = span.text.rfind(' ').unwrap_or(span.text.len());
            span.text.truncate(words);
        }
    }
    out.append(&[vec![], spans]);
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
        .map(|(id, found)| (id, found, row(health, id, found, call, now, columns)))
        .collect();
    // Drift of the workspace itself or its guard belongs to no job. A job may
    // also be named `workspace`, so an unfinished change is listed by its flag.
    let unfinished = health.unfinished.then_some(UNFINISHED);
    let shared: Vec<_> = unfinished
        .iter()
        .map(|reason| ("workspace", *reason))
        .chain(
            health
                .drift
                .iter()
                .map(|(id, reason)| (id.as_str(), reason.as_str()))
                .filter(|(id, _)| !diagnosis.contains_key(*id))
                .filter(|(id, _)| !(health.unfinished && *id == "workspace")),
        )
        .collect();

    let mut out = Report::new(columns, ascii, ReportOptions::default());
    let mode = if call.live { "live" } else { "simulation" };
    let name = if call.doctor { "Doctor" } else { "Status" };
    let mode = format!("{} {mode}", call.scheduler);
    // The header itself never wraps.
    let width = cell_width(&format!(" ajob {name}  {mode}"));
    if columns.is_some_and(|columns| width > columns) {
        out.header("ajob", name, None);
        // Indent only as far as the mode itself still fits.
        let room = columns.map_or(2, |columns| columns.saturating_sub(cell_width(&mode)));
        let indent = " ".repeat(room.min(2));
        out.append(&[vec![Span::role(format!("{indent}{mode}"), Role::Hint)]]);
    } else {
        out.header("ajob", name, Some(&mode));
    }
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
    // One command moves all of these, so they share one line.
    let versions: BTreeSet<_> = health.pinned.values().map(String::as_str).collect();
    let pinned = !versions.is_empty() && !health.unfinished;
    let listed = shared.len() + problems.len() + usize::from(pinned);
    if listed > 0 {
        out.section("Attention", Some(&listed.to_string()));
    }
    for (id, reason) in &shared {
        out.bullet(MarkerName::Fail, &format!("{id}: {reason}"), false);
        if health.unfinished
            && *id == "workspace"
            && let Some(command) = call.command("rollback", columns)
        {
            suggest(&mut out, &command, columns, ascii);
        }
    }
    if pinned {
        let versions: Vec<_> = versions.into_iter().collect();
        let detail = format!(
            "registrations run ajob {} only. {} to the Suite launcher",
            versions.join(", "),
            match health.move_blocked {
                true => "Settle the other failed registrations, then move these",
                false => "Move them",
            }
        );
        out.bullet(MarkerName::Warn, &detail, false);
        if !health.move_blocked
            && let Some(command) = call.command("install", columns)
        {
            suggest(&mut out, &command, columns, ascii);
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
            suggest(&mut out, command, columns, ascii);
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
                let due = due.map_or(String::new(), |at| ago(now.saturating_sub(at)));
                // `-` alone is an empty cell in a table.
                let id = if *id == "-" { "'-'" } else { id.as_str() };
                vec![
                    Span::role(id, Role::Accent).into(),
                    Span::role(row.state, role).into(),
                    Span::role(due, Role::Hint).into(),
                    row.detail.clone().into(),
                ]
            })
            .collect();
        let head = ["job", "state", "due", "detail"];
        // A long ID stays on one line. The JSON and the commands have all of it.
        let options = TableOptions {
            clip: true,
            ..Default::default()
        };
        out.table(&head, &cells, None, &options)?;
    }
    if call.doctor {
        let count = |marker| rows.iter().filter(|(_, _, r)| r.marker == marker).count() as i64;
        let counts = Counts {
            failed: shared.len() as i64 + count(MarkerName::Fail),
            warnings: count(MarkerName::Warn) + i64::from(pinned),
            unknown: count(MarkerName::Unknown),
            ok: count(MarkerName::Ok),
        };
        if counts.failed + counts.warnings + counts.unknown + counts.ok == 0 {
            // A summary of zeros prints nothing.
            out.append(&[vec![], vec![Span::role("No jobs checked", Role::Hint)]]);
        } else {
            summary(&mut out, &counts, columns, ascii);
        }
    }
    Ok(out)
}

/// A full disk or a closed pipe is an error to report, not a panic.
pub fn write(text: &str) -> anyhow::Result<()> {
    written(|| writeln!(stdout(), "{text}"))
}

/// Do the only output of this process, and finish it.
pub fn written(output: impl FnOnce() -> io::Result<()>) -> anyhow::Result<()> {
    writable()?;
    output().and_then(|()| stdout().flush()).map_err(unwritable)
}

pub fn unwritable(why: io::Error) -> anyhow::Error {
    anyhow::anyhow!("cannot write to stdout: {why}")
}

/// Rust drops what is written to a stdout that is not open for writing.
pub fn writable() -> anyhow::Result<()> {
    // SAFETY: the call takes no pointer and only reads the flags.
    let flags = unsafe { libc::fcntl(libc::STDOUT_FILENO, libc::F_GETFL) };
    if flags == -1 {
        return Err(unwritable(io::Error::last_os_error()));
    }
    // Linux has a fourth access mode that allows neither reading nor writing.
    match flags & libc::O_ACCMODE {
        libc::O_WRONLY | libc::O_RDWR => Ok(()),
        _ => Err(unwritable(io::Error::from_raw_os_error(libc::EBADF))),
    }
}

/// Nothing is left to tell when stderr fails, so the exit code has to do.
pub fn say(text: &str) {
    let _ = writeln!(stderr(), "{text}");
}

pub fn print(health: &Health, call: &Invocation, style: Style) -> anyhow::Result<()> {
    let tty = stdout().is_terminal();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let columns = stream_width(tty, terminal_columns(), variable);
    let lines = build(health, call, now, columns, style.ascii())
        .and_then(|report| report.render(style.color.enabled(&stream_env(tty, variable))))
        .map_err(|why| anyhow::anyhow!("cannot format the report, retry with --json: {why}"))?;
    write(&lines.join("\n"))
}

/// `ajob: <what>: <why>` on stderr. Never wrapped, because the text can carry
/// a command to copy.
pub fn error(what: &str, why: &str, style: Style) {
    let tty = stderr().is_terminal();
    let colored = style.color.enabled(&stream_env(tty, variable));
    say(&error_text(what, why, tty, colored, style.ascii()));
}

/// Only a terminal gets the marker, and the marker is the only colored part.
fn error_text(what: &str, why: &str, tty: bool, colored: bool, ascii: bool) -> String {
    let options = ErrorOptions {
        next: None,
        tty,
        ascii,
    };
    let lines = error_spans("ajob", what, why, &options, None).and_then(|lines| {
        let paint = |line: &Vec<Span>| paint(line, colored, &Default::default());
        lines.iter().map(paint).collect::<Result<Vec<_>, _>>()
    });
    lines.map_or_else(|_| format!("ajob: {what}: {why}"), |lines| lines.join("\n"))
}

#[cfg(test)]
mod tests;
