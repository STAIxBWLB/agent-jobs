mod host;
mod launchd;
mod mcp;
mod program;
mod report;
mod systemd;

use ajob_core::{
    Action, Backend, Job, Pinned, Receipt, Renderer, Source, UNFINISHED, Unit, Workspace, execute,
    tick,
};
use anyhow::{Context, Result};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, error::ErrorKind};
use launchd::LaunchAgent;
use std::{
    ffi::OsString,
    path::PathBuf,
    process::ExitCode,
    time::{Duration, Instant},
};

/// The calendar ends with the year 262142. A day less keeps every local date in it.
const LAST_INSTANT: u64 = 8_210_266_790_399;

// Help lines are at most 80 cells, which leaves 43 for a global option.
#[derive(Parser)]
#[command(version)]
#[command(about = "Inspect and exercise jobs in a scheduler workspace")]
struct Cli {
    /// The directory that holds the jobs.
    #[arg(long, global = true, value_name = "DIR")]
    workspace: Option<PathBuf>,
    /// The scheduler to use.
    #[arg(long, global = true, value_enum, default_value = "launchd")]
    #[arg(value_name = "launchd|systemd", hide_possible_values = true)]
    scheduler: Scheduler,
    /// Use the user scheduler, not the simulation.
    #[arg(long, global = true)]
    live: bool,
    /// Print JSON, not a status or doctor report.
    #[arg(long, global = true)]
    json: bool,
    /// Color the report and errors.
    #[arg(long, global = true, value_enum, default_value = "auto")]
    #[arg(value_name = "auto|always|never", hide_possible_values = true)]
    color: report::Color,
    /// Use ASCII markers.
    #[arg(long, global = true)]
    ascii: bool,
    #[command(subcommand)]
    command: Command,
}

impl Cli {
    fn style(&self) -> report::Style {
        report::Style {
            color: self.color,
            ascii: self.ascii,
        }
    }
}

#[derive(clap::ValueEnum, Clone, Copy)]
enum Scheduler {
    Launchd,
    Systemd,
}

impl Scheduler {
    fn name(self) -> &'static str {
        match self {
            Scheduler::Launchd => "launchd",
            Scheduler::Systemd => "systemd",
        }
    }

    /// This platform can run it.
    fn native(self) -> bool {
        match self {
            Scheduler::Launchd => cfg!(target_os = "macos"),
            Scheduler::Systemd => cfg!(target_os = "linux"),
        }
    }
}

struct Adapter {
    scheduler: Scheduler,
    live: bool,
}

impl Adapter {
    /// The workspace says whether it is live or simulated, and for which
    /// scheduler. `simulated` decides before anything is registered.
    fn of(workspace: &Workspace, simulated: Scheduler) -> Result<Self> {
        let (backend, live) = workspace.backend()?;
        Ok(Self {
            scheduler: match backend {
                Some(Backend::Launchd) => Scheduler::Launchd,
                Some(Backend::Systemd) => Scheduler::Systemd,
                None => simulated,
            },
            live,
        })
    }

    fn mode(&self) -> &'static str {
        if self.live { "live" } else { "simulated" }
    }

    fn supported(&self) -> Result<()> {
        anyhow::ensure!(
            !self.live || self.scheduler.native(),
            "live scheduler unsupported on this platform"
        );
        Ok(())
    }
}

impl Renderer for Adapter {
    fn host(&self) -> Option<&dyn ajob_core::Host> {
        self.live.then_some(match self.scheduler {
            Scheduler::Launchd => &LaunchAgent as &dyn ajob_core::Host,
            Scheduler::Systemd => &systemd::Systemd,
        })
    }
    fn render(&self, root: &std::path::Path, job: Option<&Job>) -> Result<Unit> {
        self.render_with(&program::registered()?, root, job)
    }

    fn pinned(
        &self,
        root: &std::path::Path,
        job: Option<&Job>,
        unit: &Unit,
    ) -> Result<Option<Pinned>> {
        for (path, version) in program::pinned(&unit.contents)? {
            if self.render_with(&path, root, job)? == *unit {
                let present = path.is_file();
                return Ok(Some(Pinned { version, present }));
            }
        }
        Ok(None)
    }
}

impl Adapter {
    fn render_with(
        &self,
        program: &std::path::Path,
        root: &std::path::Path,
        job: Option<&Job>,
    ) -> Result<Unit> {
        match self.scheduler {
            Scheduler::Launchd => launchd::render(program, root, job, self.live),
            Scheduler::Systemd => systemd::render(program, root, job, self.live),
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Preview registering jobs, or register them with --confirm.
    #[command(after_help = "Example: ajob --workspace . install --id backup")]
    Install(Selection),
    /// Like install: preview, then register with --confirm.
    #[command(after_help = "Example: ajob --workspace . start --id backup")]
    Start(Selection),
    /// Take over jobs from another scheduler.
    #[command(after_help = "Example: ajob --workspace . import maru --id backup")]
    Import {
        #[command(subcommand)]
        source: Import,
    },
    /// Preview undoing the latest change, or undo it with --confirm.
    #[command(after_help = "Example: ajob --workspace . rollback")]
    Rollback {
        /// Apply the preview with this fingerprint.
        #[arg(long, value_name = "FINGERPRINT")]
        confirm: Option<String>,
    },
    /// Run a job now, as a manual request.
    #[command(after_help = "Example: ajob --workspace . run backup")]
    Run {
        /// The job ID.
        id: String,
    },
    /// Run a job for its due fire, as a registered timer does.
    #[command(after_help = "Example: ajob --workspace . exec backup")]
    Exec {
        /// The job ID.
        id: String,
    },
    /// Calendar occurrences strictly after a Unix timestamp, in seconds.
    #[command(after_help = "Example: ajob --workspace . next backup --after 1800000000")]
    Next {
        /// The job ID.
        id: String,
        /// Unix seconds, up to 8210266790399.
        #[arg(long, value_parser = clap::value_parser!(u64).range(..=LAST_INSTANT))]
        after: u64,
        /// How many to print, up to 100.
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u8).range(1..=100))]
        count: u8,
    },
    #[command(hide = true)]
    Supervise {
        /// The job ID.
        id: String,
    },
    /// Run the jobs whose scheduled fire was missed.
    #[command(after_help = "Example: ajob --workspace . tick")]
    Tick,
    /// Report the state of every job. Exits 0 whatever it finds.
    #[command(after_help = "Example: ajob --workspace . status\n         \
                            ajob --workspace . status --json")]
    Status(Health),
    /// Check every job and sum up. Exits 1 when a job failed.
    #[command(after_help = "Example: ajob --workspace . doctor\n         \
                            ajob --workspace . doctor --json --diagnose")]
    Doctor(Health),
    /// List every job for another program, as JSON.
    ///
    /// Prints IDs, times and fixed words, never a reason or a path.
    ///
    /// The workspace says whether it is live or simulated. --live is refused.
    #[command(after_help = "Example: ajob --workspace . jobs")]
    Jobs,
    /// Describe this release to Agent Suite. Needs no workspace.
    #[command(after_help = "Example: ajob manifest --json")]
    Manifest,
    /// Serve read-only MCP tools on stdin and stdout.
    ///
    /// Without --workspace it serves the directory it starts in.
    ///
    /// The workspace says whether it is live or simulated. --live is refused.
    #[command(after_help = "Example: ajob --workspace . mcp")]
    Mcp,
}

#[derive(clap::Args)]
struct Health {
    /// With --json, add a diagnosis of each job.
    #[arg(long)]
    diagnose: bool,
}

#[derive(Subcommand)]
enum Import {
    /// Preview taking over Maru jobs, or do it with --confirm.
    #[command(after_help = "Example: ajob --workspace . import maru --id backup")]
    Maru(Selection),
}

#[derive(Args)]
struct Selection {
    /// Repeat to restrict the plan to these jobs.
    #[arg(long = "id", value_name = "ID")]
    ids: Vec<String>,
    /// Apply the preview with this fingerprint.
    #[arg(long, value_name = "FINGERPRINT")]
    confirm: Option<String>,
}

fn print(value: &impl serde::Serialize) -> Result<()> {
    report::write(&serde_json::to_string_pretty(value)?)
}

impl Command {
    fn name(&self) -> &'static str {
        match self {
            Command::Install(_) => "install",
            Command::Start(_) => "start",
            Command::Import { .. } => "import",
            Command::Rollback { .. } => "rollback",
            Command::Run { .. } => "run",
            Command::Exec { .. } => "exec",
            Command::Next { .. } => "next",
            Command::Supervise { .. } => "supervise",
            Command::Tick => "tick",
            Command::Status(_) => "status",
            Command::Doctor(_) => "doctor",
            Command::Jobs => "jobs",
            Command::Manifest => "manifest",
            Command::Mcp => "mcp",
        }
    }
}

/// The usage line of the command that `args` names, as far as they parse.
fn command_usage(args: &[OsString]) -> String {
    // Set before the command is built, or the subcommands do not inherit it.
    let parsed = Cli::command().ignore_errors(true);
    let matches = parsed.try_get_matches_from(args).ok();
    let mut command = Cli::command();
    command.build();
    let mut found = matches.as_ref().and_then(|m| m.subcommand());
    while let Some((name, matches)) = found {
        let Some(next) = command.find_subcommand(name) else {
            break;
        };
        command = next.clone();
        found = matches.subcommand();
    }
    command.render_usage().to_string()
}

/// A usage error: the message, the usage line, where to read more, exit 2.
fn usage(error: &clap::Error, args: &[OsString], style: report::Style) -> ExitCode {
    let text = error.render().to_string();
    let (message, usage) = match text.find("Usage: ") {
        Some(at) => {
            let line = text[at..].lines().next().unwrap_or_default();
            (&text[..at], line.to_owned())
        }
        None => (
            text.split("\n\nFor more information")
                .next()
                .unwrap_or(&text),
            command_usage(args),
        ),
    };
    let message = match error.kind() {
        // clap renders the whole help text here.
        ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => "a command is required",
        _ => message.trim().trim_start_matches("error: "),
    };
    refuse(message, &usage, style)
}

fn refuse(message: &str, usage: &str, style: report::Style) -> ExitCode {
    // The subcommand words of `Usage: ajob import maru [OPTIONS]`.
    let topic: String = usage
        .split(' ')
        .skip(2)
        .take_while(|word| word.starts_with(|c: char| c.is_ascii_lowercase()))
        .map(|word| format!(" {word}"))
        .collect();
    report::error("invalid arguments", message, style);
    report::say(&format!("{usage}\nRun 'ajob help{topic}' for details."));
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().collect();
    let style = report::Style::requested(&args);
    let mut command = Cli::command().color(style.color.help());
    let parsed = command.try_get_matches_from_mut(&args).and_then(|matches| {
        Cli::from_arg_matches(&matches).map_err(|error| error.format(&mut command))
    });
    let cli = match parsed {
        Ok(cli) => cli,
        Err(error) if error.use_stderr() => return usage(&error, &args, style),
        // --help and --version
        Err(error) => {
            return match report::written(|| error.print()) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    report::error("help", &format!("{error:#}"), style);
                    ExitCode::FAILURE
                }
            };
        }
    };
    let (style, name) = (cli.style(), cli.command.name());
    if cli.live && matches!(cli.command, Command::Mcp | Command::Jobs) {
        let reason = format!("{name} reads the mode from the workspace, remove --live");
        return refuse(&reason, &command_usage(&args), style);
    }
    let root = match (&cli.workspace, &cli.command) {
        (Some(root), _) => root.clone(),
        (None, Command::Manifest | Command::Mcp) => ".".into(),
        (None, _) => return refuse("specify --workspace", &command_usage(&args), style),
    };
    run(cli, root).unwrap_or_else(|error| {
        report::error(name, &format!("{error:#}"), style);
        ExitCode::FAILURE
    })
}

/// Say on stderr why this request did not succeed.
fn explain(id: &str, what: &str, receipt: &Receipt, style: report::Style) {
    let why = match receipt.guidance {
        Some(guidance) => guidance.into(),
        None if receipt.executed() => format!("{what} failed, see receipt {}", receipt.run_id),
        // A disabled, duplicate or overlapping request started nothing.
        None => {
            let outcome = report::spelled(Some(receipt.process_outcome));
            format!("{what} outcome {outcome}, see receipt {}", receipt.run_id)
        }
    };
    report::error(id, &why, style);
}

fn run(cli: Cli, root: PathBuf) -> Result<ExitCode> {
    let style = cli.style();
    let adapter = Adapter {
        scheduler: cli.scheduler,
        live: cli.live,
    };
    adapter.supported()?;
    let agent = ["CODEX_THREAD_ID", "CLAUDECODE", "AGENT_HUB_PEER"]
        .iter()
        .any(|name| std::env::var_os(name).is_some());
    let change = |action, selection: Selection| {
        // An error after the change would look like a change that failed.
        report::writable()?;
        // Timers wait for the workspace, so no command holds it while it writes
        // to a reader that may have stopped.
        let plan = Workspace::lock(&root)?.change(
            &adapter,
            action,
            &selection.ids,
            selection.confirm.as_deref(),
            agent,
        )?;
        match print(&plan) {
            // Repeating a rollback would undo an earlier change too.
            Err(error) if plan.applied => {
                Err(error.context("the change is applied, do not repeat it"))
            }
            printed => printed,
        }
    };
    let ok = match cli.command {
        Command::Install(s) => {
            change(Action::Install, s)?;
            true
        }
        Command::Start(s) => {
            change(Action::Start, s)?;
            true
        }
        Command::Import {
            source: Import::Maru(s),
        } => {
            change(Action::Import, s)?;
            true
        }
        Command::Rollback { confirm } => {
            change(
                Action::Rollback,
                Selection {
                    ids: vec![],
                    confirm,
                },
            )?;
            true
        }
        Command::Run { ref id } | Command::Exec { ref id } => {
            let source = if matches!(cli.command, Command::Run { .. }) {
                Source::Manual
            } else {
                Source::Calendar
            };
            let receipt = execute(&root, &adapter, id, source)?;
            // First, so that a failed write of the receipt cannot hide it.
            let explained = receipt.guidance.is_some() || !receipt.ok();
            if explained {
                explain(id, "run", &receipt, style);
            }
            match print(&receipt) {
                // A caller must not repeat a run only because of this error.
                Err(error) if !explained => {
                    let run = &receipt.run_id;
                    return Err(error.context(format!("run succeeded, see receipt {run}")));
                }
                printed => printed?,
            }
            receipt.ok()
        }
        Command::Next { id, after, count } => {
            let workspace = Workspace::lock(&root)?;
            workspace.check_mode(&adapter)?;
            let runs = workspace.next_runs(&id, after, count.into())?;
            drop(workspace);
            print(&runs)?;
            true
        }
        Command::Supervise { id } => {
            return Ok(ajob_core::supervise(&root, &id)?.into());
        }
        Command::Tick => {
            let mut receipts = Vec::new();
            let mut ok = true;
            tick(&root, &adapter, |id, result| match result {
                Ok(receipt) => {
                    if !receipt.ok() {
                        explain(id, "recovery", &receipt, style);
                        ok = false;
                    }
                    receipts.push(receipt);
                }
                Err(error) => {
                    report::error(id, &format!("{error:#}"), style);
                    ok = false;
                }
            })?;
            print(&receipts)?;
            ok
        }
        Command::Status(ref health) | Command::Doctor(ref health) => {
            let workspace = Workspace::lock(&root)?;
            let doctor = matches!(cli.command, Command::Doctor(_));
            let call = report::Invocation {
                workspace: &root,
                scheduler: cli.scheduler.name(),
                live: cli.live,
                doctor,
            };
            let report = if health.diagnose || !cli.json {
                workspace.diagnose(&adapter)
            } else {
                workspace.status(&adapter)
            };
            let report = match report {
                Err(error) if !cli.json && workspace.first_change_unfinished(&adapter) => {
                    return Err(match call.command("rollback", None) {
                        Some(next) => error.context(format!("{UNFINISHED} with `{next}`")),
                        None => error.context(UNFINISHED),
                    });
                }
                report => report?,
            };
            drop(workspace);
            if cli.json {
                print(&report)?;
            } else {
                report::print(&report, &call, style)?;
            }
            !doctor || report.healthy()
        }
        Command::Jobs => {
            // The console panel stops this process after 4 seconds.
            let end = Instant::now() + Duration::from_secs(3);
            let _ = host::DEADLINE.set(end);
            let read = || {
                let root = root
                    .canonicalize()
                    .context("open the workspace directory")?;
                let workspace = Workspace::lock_within(&root, &root, mcp::LOCK_WAIT)?;
                // Without an inventory nothing is registered, which is no error.
                if let Some(jobs) = workspace.declared()? {
                    return Ok((None, jobs));
                }
                let adapter = Adapter::of(&workspace, cli.scheduler)?;
                adapter.supported()?;
                let jobs = workspace.entries(&adapter)?;
                // A query that ran out of time says nothing about its job.
                anyhow::ensure!(Instant::now() < end, "the scheduler queries timed out");
                Ok((Some(adapter.mode()), jobs))
            };
            // The caller can show what this prints, and an error can quote the
            // workspace. A reader that stops reading must not keep it locked.
            let (mode, jobs) = read().map_err(|error| anyhow::anyhow!(mcp::failure(&error)))?;
            print(&serde_json::json!({"api":1, "mode":mode, "jobs":jobs}))?;
            true
        }
        Command::Manifest => {
            print(&mcp::manifest())?;
            true
        }
        Command::Mcp => {
            mcp::run(&root, cli.scheduler)?;
            true
        }
    };
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_command_has_a_summary_and_examples_that_parse() {
        let mut root = Cli::command();
        // Adds the options that clap generates and the global ones.
        root.build();
        let mut open = vec![root];
        while let Some(command) = open.pop() {
            let nested = command.get_subcommands();
            let nested = nested.filter(|c| !c.is_hide_set() && c.get_name() != "help");
            open.extend(nested.cloned());
            let name = command.get_name();
            assert!(command.get_about().is_some(), "{name}");
            for argument in command.get_arguments() {
                let help = argument.get_help().map(ToString::to_string);
                let lines = help.map_or(0, |help| help.lines().count());
                assert_eq!(lines, 1, "{name}: {}", argument.get_id());
            }
            if name == "ajob" {
                continue;
            }
            let help = command.get_after_help().expect(name).to_string();
            for line in help.lines() {
                let example = line.trim_start_matches("Example:").trim();
                let parsed = Cli::try_parse_from(example.split(' '));
                assert!(parsed.is_ok() && example.contains(name), "{example}");
            }
        }
    }
}
