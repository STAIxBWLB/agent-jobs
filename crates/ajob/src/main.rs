mod host;
mod launchd;
mod report;
mod systemd;

use ajob_core::{
    Action, Job, Receipt, Renderer, Source, UNFINISHED, Unit, Workspace, execute, tick,
};
use anyhow::Result;
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, error::ErrorKind};
use launchd::LaunchAgent;
use std::{ffi::OsString, path::PathBuf, process::ExitCode};

/// The calendar ends with the year 262142. A day less keeps every local date in it.
const LAST_INSTANT: u64 = 8_210_266_790_399;

// Help lines are at most 80 cells, which leaves 43 for a global option.
#[derive(Parser)]
#[command(version)]
#[command(about = "Inspect and exercise jobs in a scheduler workspace")]
struct Cli {
    #[arg(long, global = true)]
    workspace: Option<PathBuf>,
    #[arg(long, global = true, value_enum, default_value = "launchd")]
    #[arg(value_name = "launchd|systemd", hide_possible_values = true)]
    scheduler: Scheduler,
    /// Use the user scheduler, not the simulation.
    #[arg(long, global = true)]
    live: bool,
    /// Print JSON, needed by status and doctor.
    #[arg(long, global = true)]
    json: bool,
    /// Color the report and errors.
    #[arg(long, global = true, value_enum, default_value = "auto")]
    #[arg(value_name = "auto|always|never", hide_possible_values = true)]
    color: report::Color,
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::ValueEnum, Clone, Copy)]
enum Scheduler {
    Launchd,
    Systemd,
}

struct Adapter {
    scheduler: Scheduler,
    live: bool,
}

impl Renderer for Adapter {
    fn host(&self) -> Option<&dyn ajob_core::Host> {
        self.live.then_some(match self.scheduler {
            Scheduler::Launchd => &LaunchAgent as &dyn ajob_core::Host,
            Scheduler::Systemd => &systemd::Systemd,
        })
    }
    fn render(&self, root: &std::path::Path, job: Option<&Job>) -> Result<Unit> {
        match self.scheduler {
            Scheduler::Launchd => launchd::render(root, job, self.live),
            Scheduler::Systemd => systemd::render(root, job, self.live),
        }
    }
}

#[derive(Subcommand)]
enum Command {
    Install(Selection),
    Start(Selection),
    Import {
        #[command(subcommand)]
        source: Import,
    },
    Rollback {
        #[arg(long)]
        confirm: Option<String>,
    },
    Run {
        id: String,
    },
    Exec {
        id: String,
    },
    /// Calendar occurrences strictly after a Unix timestamp, in seconds.
    Next {
        id: String,
        #[arg(long, value_parser = clap::value_parser!(u64).range(..=LAST_INSTANT))]
        after: u64,
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u8).range(1..=100))]
        count: u8,
    },
    #[command(hide = true)]
    Supervise {
        id: String,
    },
    Tick,
    Status(Health),
    Doctor(Health),
}

#[derive(clap::Args)]
struct Health {
    /// With --json, add a diagnosis of each job.
    #[arg(long)]
    diagnose: bool,
}

#[derive(Subcommand)]
enum Import {
    Maru(Selection),
}

#[derive(Args)]
struct Selection {
    /// Repeat to restrict the plan to these jobs.
    #[arg(long = "id")]
    ids: Vec<String>,
    #[arg(long)]
    confirm: Option<String>,
}

fn print(value: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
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
fn usage(error: &clap::Error, args: &[OsString], color: report::Color) -> ExitCode {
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
    refuse(message, &usage, color)
}

fn refuse(message: &str, usage: &str, color: report::Color) -> ExitCode {
    // The subcommand words of `Usage: ajob import maru [OPTIONS]`.
    let topic: String = usage
        .split(' ')
        .skip(2)
        .take_while(|word| word.starts_with(|c: char| c.is_ascii_lowercase()))
        .map(|word| format!(" {word}"))
        .collect();
    report::error("invalid arguments", message, color);
    eprintln!("{usage}\nRun 'ajob help{topic}' for details.");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().collect();
    let color = report::Color::requested(&args);
    let mut command = Cli::command().color(color.help());
    let parsed = command.try_get_matches_from_mut(&args).and_then(|matches| {
        Cli::from_arg_matches(&matches).map_err(|error| error.format(&mut command))
    });
    let cli = match parsed {
        Ok(cli) => cli,
        Err(error) if error.use_stderr() => return usage(&error, &args, color),
        // --help and --version
        Err(error) => error.exit(),
    };
    let (color, name) = (cli.color, cli.command.name());
    let Some(root) = cli.workspace.clone() else {
        return refuse("specify --workspace", &command_usage(&args), color);
    };
    run(cli, root).unwrap_or_else(|error| {
        report::error(name, &format!("{error:#}"), color);
        ExitCode::FAILURE
    })
}

/// Say on stderr why this request did not succeed.
fn explain(id: &str, what: &str, receipt: &Receipt, color: report::Color) {
    let why = match receipt.guidance {
        Some(guidance) => guidance.into(),
        None if receipt.executed() => format!("{what} failed, see receipt {}", receipt.run_id),
        // A disabled, duplicate or overlapping request started nothing.
        None => {
            let outcome = report::spelled(Some(receipt.process_outcome));
            format!("{what} outcome {outcome}, see receipt {}", receipt.run_id)
        }
    };
    report::error(id, &why, color);
}

fn run(cli: Cli, root: PathBuf) -> Result<ExitCode> {
    let color = cli.color;
    let adapter = Adapter {
        scheduler: cli.scheduler,
        live: cli.live,
    };
    if cli.live {
        anyhow::ensure!(
            match cli.scheduler {
                Scheduler::Launchd => cfg!(target_os = "macos"),
                Scheduler::Systemd => cfg!(target_os = "linux"),
            },
            "live scheduler unsupported on this platform"
        );
    }
    let agent = ["CODEX_THREAD_ID", "CLAUDECODE", "AGENT_HUB_PEER"]
        .iter()
        .any(|name| std::env::var_os(name).is_some());
    let change = |action, selection: Selection| {
        let workspace = Workspace::lock(&root)?;
        print(&workspace.change(
            &adapter,
            action,
            &selection.ids,
            selection.confirm.as_deref(),
            agent,
        )?)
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
            print(&receipt)?;
            if receipt.guidance.is_some() || !receipt.ok() {
                explain(id, "run", &receipt, color);
            }
            receipt.ok()
        }
        Command::Next { id, after, count } => {
            let workspace = Workspace::lock(&root)?;
            workspace.check_mode(&adapter)?;
            print(&workspace.next_runs(&id, after, count.into())?)?;
            true
        }
        Command::Supervise { id } => {
            return Ok(ajob_core::supervise(&root, &id)?.into());
        }
        Command::Tick => {
            let mut receipts = Vec::new();
            let mut ok = true;
            for job in tick(&root, &adapter)? {
                match job.result {
                    Ok(receipt) => {
                        if !receipt.ok() {
                            explain(&job.id, "recovery", &receipt, color);
                            ok = false;
                        }
                        receipts.push(receipt);
                    }
                    Err(error) => {
                        report::error(&job.id, &format!("{error:#}"), color);
                        ok = false;
                    }
                }
            }
            print(&receipts)?;
            ok
        }
        Command::Status(ref health) | Command::Doctor(ref health) => {
            let workspace = Workspace::lock(&root)?;
            let doctor = matches!(cli.command, Command::Doctor(_));
            let call = report::Invocation {
                workspace: &root,
                scheduler: match cli.scheduler {
                    Scheduler::Launchd => "launchd",
                    Scheduler::Systemd => "systemd",
                },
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
            if cli.json {
                print(&report)?;
            } else {
                report::print(&report, &call, color)?;
            }
            !doctor || report.healthy()
        }
    };
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
