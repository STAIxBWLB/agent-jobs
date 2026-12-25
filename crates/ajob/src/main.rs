mod host;
mod launchd;
mod systemd;

use ajob_core::{Action, Job, Renderer, Source, Unit, Workspace, execute, tick};
use anyhow::Result;
use clap::{Args, Parser, Subcommand};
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
    /// Add inventory, due fire and verification for each job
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

fn main() -> Result<ExitCode> {
    let cli = Cli::parse();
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
    let root = cli
        .workspace
        .ok_or_else(|| anyhow::anyhow!("specify --workspace for the simulation"))?;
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
                eprintln!("{id}: {guidance}");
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
                                eprintln!("{}: {guidance}", job.id);
                            } else {
                                eprintln!(
                                    "{}: recovery failed, see receipt {}",
                                    job.id, receipt.run_id
                                );
                            }
                            ok = false;
                        }
                        receipts.push(receipt);
                    }
                    Err(error) => {
                        eprintln!("{}: {error}", job.id);
                        ok = false;
                    }
                }
            }
            print(&receipts)?;
            ok
        }
        Command::Status(ref health) | Command::Doctor(ref health) => {
            let workspace = Workspace::lock(&root)?;
            let report = if health.diagnose {
                workspace.diagnose(&adapter)?
            } else {
                workspace.status(&adapter)?
            };
            print(&report)?;
            matches!(cli.command, Command::Status(_)) || report.healthy()
        }
    };
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
