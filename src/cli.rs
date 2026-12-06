use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand, ValueEnum};
use serde::Serialize;

use crate::contracts::{MAX_EVALUATION_BYTES, TaskSpec};
use crate::runtime;
use crate::store::Store;

#[derive(Parser)]
#[command(
    version,
    about = "Run and inspect Codex tasks for the CLI iteration demo"
)]
struct Cli {
    /// Private directory for this Runtime's database, artifacts, and worktrees.
    #[arg(long)]
    state: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Input {
        #[command(subcommand)]
        command: InputCommand,
    },
    Approval {
        #[command(subcommand)]
        command: ApprovalCommand,
    },
    Task {
        #[command(subcommand)]
        command: TaskCommand,
    },
    Worker {
        #[command(subcommand)]
        command: WorkerCommand,
    },
    Artifact {
        #[command(subcommand)]
        command: ArtifactCommand,
    },
}

#[derive(Subcommand)]
enum InputCommand {
    Respond {
        request_id: String,
        #[arg(long)]
        answers_file: PathBuf,
    },
}
#[derive(Subcommand)]
enum ApprovalCommand {
    Respond {
        request_id: String,
        #[arg(long, value_parser = ["accept", "decline"])]
        decision: String,
    },
}

#[derive(Subcommand)]
enum WorkerCommand {
    Register { worker_id: String },
}

#[derive(Subcommand)]
enum TaskCommand {
    /// Submit a task and drive its Codex turn in the foreground.
    Run {
        #[arg(long)]
        socket: PathBuf,
        #[arg(long)]
        spec: PathBuf,
        #[arg(long, default_value = "default")]
        worker: String,
        #[arg(long)]
        writer: bool,
        #[arg(long)]
        interactive: bool,
        #[arg(long, default_value = "agent-cluster-local")]
        history_namespace: String,
        #[arg(long, default_value_t = 180, value_parser = clap::value_parser!(u64).range(1..=3600))]
        timeout_seconds: u64,
    },
    /// Reattach to a known turn or finish settling its recorded result.
    Recover {
        task_id: String,
        #[arg(long)]
        socket: PathBuf,
        #[arg(long, default_value = "agent-cluster-local")]
        history_namespace: String,
        #[arg(long, default_value_t = 180, value_parser = clap::value_parser!(u64).range(1..=3600))]
        timeout_seconds: u64,
    },
    InputRequests {
        task_id: String,
    },
    Approvals {
        task_id: String,
    },
    Cancel {
        task_id: String,
    },
    /// Return the latest recorded state of a task.
    Status {
        task_id: String,
    },
    /// List the registered artifacts for a task.
    Artifacts {
        task_id: String,
    },
}

#[derive(Subcommand)]
enum ArtifactCommand {
    /// Write the verified artifact bytes to stdout.
    Read { artifact_id: String },
    /// Attach an external evaluation to a completed task.
    Register {
        #[arg(long)]
        task: String,
        #[arg(long, value_enum)]
        kind: RegistrationKind,
        #[arg(long)]
        file: PathBuf,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum RegistrationKind {
    Evaluation,
}

pub(crate) async fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Input {
            command:
                InputCommand::Respond {
                    request_id,
                    answers_file,
                },
        } => {
            let answers = serde_json::from_slice(&read_input(&answers_file, 64 * 1024)?)?;
            print_json(&Store::open_existing(&cli.state)?.queue_reply(
                &request_id,
                Some(answers),
                None,
            )?)
        }
        Command::Approval {
            command:
                ApprovalCommand::Respond {
                    request_id,
                    decision,
                },
        } => print_json(&Store::open_existing(&cli.state)?.queue_reply(
            &request_id,
            None,
            Some(&decision),
        )?),
        Command::Task { command } => match command {
            TaskCommand::Run {
                socket,
                spec,
                worker,
                writer,
                interactive,
                history_namespace,
                timeout_seconds,
            } => {
                let mut spec: TaskSpec = serde_json::from_slice(&read_input(&spec, 64 * 1024)?)
                    .context("invalid task spec")?;
                spec.writer |= writer;
                spec.interactive |= interactive;
                spec.validate()?;
                let mut store = Store::open(&cli.state)?;
                let status = runtime::run(
                    &mut store,
                    &spec,
                    &socket,
                    &history_namespace,
                    &worker,
                    Duration::from_secs(timeout_seconds),
                )
                .await?;
                print_json(&status)
            }
            TaskCommand::Recover {
                task_id,
                socket,
                history_namespace,
                timeout_seconds,
            } => {
                let mut store = Store::open_existing(&cli.state)?;
                let status = runtime::recover(
                    &mut store,
                    &task_id,
                    &socket,
                    &history_namespace,
                    Duration::from_secs(timeout_seconds),
                )
                .await?;
                print_json(&status)
            }
            TaskCommand::InputRequests { task_id } => {
                print_json(&Store::open_existing(&cli.state)?.list_requests(&task_id, false)?)
            }
            TaskCommand::Approvals { task_id } => {
                print_json(&Store::open_existing(&cli.state)?.list_requests(&task_id, true)?)
            }
            TaskCommand::Cancel { task_id } => print_json(&runtime::cancel(
                &mut Store::open_existing(&cli.state)?,
                &task_id,
            )?),
            TaskCommand::Status { task_id } => {
                print_json(&Store::open_read_only(&cli.state)?.status(&task_id)?)
            }
            TaskCommand::Artifacts { task_id } => {
                print_json(&Store::open_read_only(&cli.state)?.artifacts(&task_id)?)
            }
        },
        Command::Worker {
            command: WorkerCommand::Register { worker_id },
        } => {
            Store::open(&cli.state)?.register_worker(&worker_id)?;
            print_json(&serde_json::json!({"worker_id": worker_id}))
        }
        Command::Artifact { command } => match command {
            ArtifactCommand::Read { artifact_id } => {
                let bytes = Store::open_read_only(&cli.state)?.read_artifact(&artifact_id)?;
                Ok(io::stdout().lock().write_all(&bytes)?)
            }
            ArtifactCommand::Register {
                task,
                kind: RegistrationKind::Evaluation,
                file,
            } => {
                let body = read_input(&file, MAX_EVALUATION_BYTES)?;
                let mut store = Store::open(&cli.state)?;
                print_json(&store.register_evaluation(&task, &body)?)
            }
        },
    }
}

fn read_input(path: &Path, max_bytes: usize) -> Result<Vec<u8>> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut bytes = Vec::new();
    file.take((max_bytes + 1) as u64).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= max_bytes,
        "{} exceeds the size limit",
        path.display()
    );
    Ok(bytes)
}

fn print_json(value: &impl Serialize) -> Result<()> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, value)?;
    Ok(writeln!(stdout)?)
}
