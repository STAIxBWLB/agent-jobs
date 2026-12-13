mod launchd;

use ajob_core::{Action, Source, Workspace, execute, tick};
use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use launchd::LaunchAgent;
use std::{path::PathBuf, process::ExitCode};

#[derive(Parser)]
#[command(about = "Inspect and exercise jobs in a simulated scheduler workspace")]
struct Cli {
    #[arg(long, global = true)]
    workspace: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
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
    Tick,
    Status,
    Doctor,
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
    let root = cli
        .workspace
        .ok_or_else(|| anyhow::anyhow!("specify --workspace for the simulation"))?;
    let agent = ["CODEX_THREAD_ID", "CLAUDECODE", "AGENT_HUB_PEER"]
        .iter()
        .any(|name| std::env::var_os(name).is_some());
    let change = |action, selection: Selection| {
        let workspace = Workspace::lock(&root)?;
        print(&workspace.change(
            &LaunchAgent,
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
            let receipt = execute(&root, &LaunchAgent, id, source)?;
            print(&receipt)?;
            if let Some(guidance) = receipt.guidance {
                eprintln!("{id}: {guidance}");
            }
            receipt.ok()
        }
        Command::Tick => {
            let mut receipts = Vec::new();
            let mut ok = true;
            for job in tick(&root, &LaunchAgent)? {
                match job.result {
                    Ok(receipt) => {
                        if !receipt.ok() {
                            eprintln!(
                                "{}: recovery failed, see receipt {}",
                                job.id, receipt.run_id
                            );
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
        Command::Status | Command::Doctor => {
            let report = Workspace::lock(&root)?.status(&LaunchAgent)?;
            print(&report)?;
            matches!(cli.command, Command::Status) || report.healthy()
        }
    };
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
