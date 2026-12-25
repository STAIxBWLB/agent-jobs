mod host;
mod launchd;
mod report;
mod systemd;

use ajob_core::{Action, Job, Renderer, Source, Unit, Workspace, execute, tick};
use anyhow::Result;
use clap::{Args, CommandFactory, Parser, Subcommand, error::ErrorKind};
use launchd::LaunchAgent;
use std::{path::PathBuf, process::ExitCode};

#[derive(Parser)]
#[command(version)]
#[command(about = "Inspect and exercise jobs in a scheduler workspace")]
struct Cli {
    #[arg(long, global = true)]
    workspace: Option<PathBuf>,
    #[arg(long, global = true, value_enum, default_value = "launchd")]
    scheduler: Scheduler,
    /// Use the selected platform's user scheduler instead of simulation.
    #[arg(long, global = true)]
    live: bool,
    /// Print JSON. Every command except `status` and `doctor` always does.
    #[arg(long, global = true)]
    json: bool,
    /// Color the report and errors. JSON is never colored.
    #[arg(long, global = true, value_enum, default_value = "auto")]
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
        #[arg(long)]
        after: u64,
        #[arg(long, default_value_t = 5)]
        count: usize,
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
    /// With --json, add inventory, due fire and verification for each job
    #[arg(long)]
    diagnose: bool,
}

#[derive(Subcommand)]
enum Import {
    Maru(Selection),
}

#[derive(Args)]
struct Selection {
    /// Repeat to restrict the plan to specific jobs.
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

/// A usage error: the message, the usage line, where to read more, exit 2.
fn usage(error: &clap::Error, color: report::Color) -> ExitCode {
    let text = error.render().to_string();
    let (message, usage) = match text.find("Usage: ") {
        Some(at) => (&text[..at], text[at..].lines().next().unwrap_or_default()),
        None => (
            text.split("\n\nFor more information")
                .next()
                .unwrap_or(&text),
            "Usage: ajob [OPTIONS] <COMMAND>",
        ),
    };
    let message = match error.kind() {
        // clap renders the whole help text here.
        ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => "a command is required",
        _ => message.trim().trim_start_matches("error: "),
    };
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
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) if error.use_stderr() => {
            let args: Vec<_> = std::env::args_os().collect();
            return usage(&error, report::Color::requested(&args));
        }
        // --help and --version
        Err(error) => error.exit(),
    };
    let (color, name) = (cli.color, cli.command.name());
    let Some(root) = cli.workspace.clone() else {
        let error = Cli::command().error(
            ErrorKind::MissingRequiredArgument,
            "specify --workspace for the simulation",
        );
        return usage(&error, color);
    };
    run(cli, root).unwrap_or_else(|error| {
        report::error(name, &format!("{error:#}"), color);
        ExitCode::FAILURE
    })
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
            if let Some(guidance) = receipt.guidance {
                report::error(id, guidance, color);
            } else if !receipt.ok() {
                let why = format!("run failed, see receipt {}", receipt.run_id);
                report::error(id, &why, color);
            }
            receipt.ok()
        }
        Command::Next { id, after, count } => {
            let workspace = Workspace::lock(&root)?;
            workspace.check_mode(&adapter)?;
            print(&workspace.next_runs(&id, after, count)?)?;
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
                            if let Some(guidance) = receipt.guidance {
                                report::error(&job.id, guidance, color);
                            } else {
                                let why =
                                    format!("recovery failed, see receipt {}", receipt.run_id);
                                report::error(&job.id, &why, color);
                            }
                            ok = false;
                        }
                        receipts.push(receipt);
                    }
                    Err(error) => {
                        report::error(&job.id, &error.to_string(), color);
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
            let report = if health.diagnose || !cli.json {
                workspace.diagnose(&adapter)?
            } else {
                workspace.status(&adapter)?
            };
            if cli.json {
                print(&report)?;
            } else {
                let call = report::Invocation {
                    workspace: &root,
                    scheduler: match cli.scheduler {
                        Scheduler::Launchd => "launchd",
                        Scheduler::Systemd => "systemd",
                    },
                    live: cli.live,
                    doctor,
                };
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
