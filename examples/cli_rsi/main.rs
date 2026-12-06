mod evaluation;
mod fixture;
mod parallel;

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use clap::Parser;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tempfile::NamedTempFile;

use self::evaluation::Evaluation;
use self::fixture::seed_fixture;

const ADD_FORMAT: &str = concat!(
    "Add the option line '  --format text|json  Select the output format.' ",
    "under Options in help.txt. Preserve the Examples section exactly and do not add a JSON example. ",
    "Update prompt.md to document the existing --format text and --format json options."
);
const ADD_EXAMPLE: &str = concat!(
    "Use the evaluation of the previous task. Preserve the options in help.txt and preserve prompt.md. ",
    "Add the exact line '  demo-cli --format json' under Examples."
);

#[derive(Parser)]
#[command(about = "Use the public CLI to run a two-step help and prompt iteration")]
struct Args {
    #[arg(long)]
    runtime: PathBuf,
    #[arg(long, required_unless_present = "config", conflicts_with = "config")]
    socket: Option<PathBuf>,
    #[arg(long, requires = "repo")]
    config: Option<PathBuf>,
    #[arg(long, requires = "config")]
    repo: Option<PathBuf>,
    #[arg(long, default_value = "default")]
    project: String,
    #[arg(long, default_value = "default")]
    worker: String,
    /// Submit three independent steps and report their current state.
    #[arg(long, requires = "config", value_delimiter = ',')]
    parallel_workers: Option<Vec<String>>,
    /// Explicitly replace this failed parallel task with one new submission.
    #[arg(long, requires = "parallel_workers")]
    retry_failed: Option<String>,
    #[arg(long)]
    state: PathBuf,
    #[arg(long)]
    run_id: String,
    /// Return after evaluating A if B has not been submitted.
    #[arg(long)]
    stop_after_a: bool,
}

struct Demo {
    runtime: PathBuf,
    socket: Option<PathBuf>,
    config: Option<PathBuf>,
    repo: Option<PathBuf>,
    project: String,
    worker: String,
    state: PathBuf,
    directory: PathBuf,
}

#[derive(Deserialize, Serialize)]
struct Run {
    #[serde(default = "extension_version")]
    version: u32,
    #[serde(default)]
    repo: Option<PathBuf>,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    worker: Option<String>,
    #[serde(default)]
    result_a: Option<Evaluation>,
    #[serde(default)]
    result_b: Option<Evaluation>,
    run_id: String,
    base_commit: String,
    key_a: String,
    key_b: String,
    task_a: Option<String>,
    task_b: Option<String>,
    evaluation_a: Option<String>,
    evaluation_b: Option<String>,
}

const fn extension_version() -> u32 {
    1
}

#[derive(Deserialize, Serialize)]
struct TaskStatus {
    task_id: String,
    status: String,
    attention: Vec<String>,
    reason: Option<String>,
}

fn main() -> Result<()> {
    let args = Args::parse();
    ensure!(
        (1..=64).contains(&args.run_id.len())
            && args
                .run_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte)),
        "run-id must contain 1 to 64 letters, digits, hyphens, or underscores"
    );
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&args.state)?;
    let state = args.state.canonicalize()?;
    ensure!(
        state.metadata()?.permissions().mode() & 0o077 == 0,
        "state directory must be private (0700)"
    );
    let directory = state.join("demo-runs").join(&args.run_id);
    fs::create_dir_all(&directory)?;
    ensure!(
        directory.canonicalize()? == directory,
        "demo directory must be inside the state directory"
    );
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join("run.lock"))?;
    lock.try_lock()
        .context("the reference workflow is already in use")?;

    let demo = Demo {
        runtime: args
            .runtime
            .canonicalize()
            .context("locate the agent-cluster binary")?,
        socket: args.socket,
        config: args.config,
        repo: args.repo.map(fs::canonicalize).transpose()?,
        project: args.project,
        worker: args.worker,
        state,
        directory,
    };
    if let Some(workers) = args.parallel_workers {
        return parallel::run(&demo, &args.run_id, &workers, args.retry_failed.as_deref());
    }
    let mut run = demo.load_or_initialize(&args.run_id)?;
    let a = demo.submit(&run, &run.key_a, ADD_FORMAT, None)?;
    record_id(&mut run.task_a, &a.task_id)?;
    demo.save(&run)?;
    let a = demo.wait(a)?;
    if demo.report_pending(&run, &a)? {
        return Ok(());
    }
    require_completed(&a)?;
    if run.result_a.is_none() {
        run.result_a = Some(demo.evaluate(&a.task_id)?);
        demo.save(&run)?;
    }
    let first = run.result_a.clone().context("missing saved evaluation A")?;
    ensure!(
        !first.passed,
        "step A must leave the JSON example for step B"
    );
    record_id(&mut run.evaluation_a, &first.report_id)?;
    demo.save(&run)?;

    if args.stop_after_a && run.task_b.is_none() {
        println!(
            "{}",
            json!({
                "run_id": run.run_id, "status": "awaiting_follow_up",
                "task_a": run.task_a, "evaluation_a": run.evaluation_a,
            })
        );
        return Ok(());
    }

    let b = demo.submit(&run, &run.key_b, ADD_EXAMPLE, Some(&first))?;
    record_id(&mut run.task_b, &b.task_id)?;
    demo.save(&run)?;
    let b = demo.wait(b)?;
    if demo.report_pending(&run, &b)? {
        return Ok(());
    }
    require_completed(&b)?;
    if run.result_b.is_none() {
        run.result_b = Some(demo.evaluate(&b.task_id)?);
        demo.save(&run)?;
    }
    let second = run.result_b.clone().context("missing saved evaluation B")?;
    record_id(&mut run.evaluation_b, &second.report_id)?;
    demo.save(&run)?;
    ensure!(
        second.passed,
        "step B did not add the required JSON example"
    );
    println!(
        "{}",
        json!({
            "run_id": run.run_id, "status": "passed", "base_commit": run.base_commit, "extension_version": run.version,
            "task_a": run.task_a, "task_b": run.task_b, "evaluation_a": run.evaluation_a,
            "evaluation_b": run.evaluation_b, "change_set_a": first.change_set,
            "change_set_b": second.change_set, "help": second.stdout,
        })
    );
    Ok(())
}

impl Demo {
    fn command(&self) -> Command {
        let mut command = Command::new(&self.runtime);
        command.arg("--state").arg(&self.state);
        command
    }

    fn load_or_initialize(&self, run_id: &str) -> Result<Run> {
        let checkpoint = self.directory.join("run.json");
        match fs::read(&checkpoint) {
            Ok(bytes) => {
                let run: Run =
                    serde_json::from_slice(&bytes).context("invalid workflow checkpoint")?;
                ensure!(
                    run.run_id == run_id
                        && run.version == extension_version()
                        && run.repo == self.repo
                        && run.project.as_deref().unwrap_or("default") == self.project
                        && run.worker.as_deref().unwrap_or("default") == self.worker,
                    "workflow checkpoint belongs to a different run"
                );
                Ok(run)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let base_commit = self.base_commit()?;
                let run = Run {
                    version: extension_version(),
                    repo: self.repo.clone(),
                    project: Some(self.project.clone()),
                    worker: Some(self.worker.clone()),
                    result_a: None,
                    result_b: None,
                    run_id: run_id.to_owned(),
                    base_commit,
                    key_a: format!("cli-rsi/{run_id}/a"),
                    key_b: format!("cli-rsi/{run_id}/b"),
                    task_a: None,
                    task_b: None,
                    evaluation_a: None,
                    evaluation_b: None,
                };
                self.save(&run)?;
                Ok(run)
            }
            Err(error) => Err(error).context("read workflow checkpoint"),
        }
    }

    fn save(&self, run: &Run) -> Result<()> {
        write_json(&self.directory, "run.json", run)
    }

    fn submit(
        &self,
        run: &Run,
        key: &str,
        goal: &str,
        parent: Option<&Evaluation>,
    ) -> Result<TaskStatus> {
        let mut spec = json!({
            "idempotency_key": key, "goal": goal, "repo": self.repo_path(),
            "base_commit": run.base_commit,
            "input_changeset": parent.map(|evaluation| &evaluation.change_set),
            "evaluation": parent.map(|evaluation| &evaluation.report_id),
        });
        let name = if parent.is_some() {
            "task-b.json"
        } else {
            "task-a.json"
        };
        let path = self.directory.join(name);
        match fs::read(&path) {
            Ok(bytes) => {
                // A replay must keep the original goal even if the example prompt changed.
                let saved: Value =
                    serde_json::from_slice(&bytes).context("invalid saved task spec")?;
                let goal = saved
                    .get("goal")
                    .and_then(Value::as_str)
                    .context("saved task goal is missing")?;
                spec["goal"] = json!(goal);
                ensure!(
                    saved == spec,
                    "saved task spec disagrees with the workflow inputs"
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                write_json(&self.directory, name, &spec)?;
            }
            Err(error) => return Err(error).context("read saved task spec"),
        }
        self.submit_path(&path, &self.worker)
    }

    fn repo_path(&self) -> PathBuf {
        self.repo
            .clone()
            .unwrap_or_else(|| self.directory.join("repo"))
    }

    fn base_commit(&self) -> Result<String> {
        if let Some(repo) = &self.repo {
            let bytes = output(Command::new("git").arg("-C").arg(repo).args([
                "rev-parse",
                "--verify",
                "HEAD",
            ]))?;
            Ok(String::from_utf8(bytes)?.trim().to_owned())
        } else {
            seed_fixture(&self.repo_path())
        }
    }

    fn submit_path(&self, path: &Path, worker: &str) -> Result<TaskStatus> {
        let mut command = self.command();
        if let Some(config) = &self.config {
            command
                .args(["task", "submit", "--config"])
                .arg(config)
                .args(["--project", &self.project]);
        } else {
            command.args(["task", "run", "--socket"]).arg(
                self.socket
                    .as_deref()
                    .context("missing App Server socket")?,
            );
        }
        run_json(command.args(["--worker", worker, "--spec"]).arg(path))
    }

    fn status(&self, id: &str) -> Result<TaskStatus> {
        run_json(self.command().args(["task", "status", id]))
    }

    fn wait(&self, mut task: TaskStatus) -> Result<TaskStatus> {
        let deadline = Instant::now() + Duration::from_secs(180);
        while self.config.is_some()
            && matches!(task.status.as_str(), "queued" | "assigned" | "running")
            && task.attention.is_empty()
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(250));
            task = self.status(&task.task_id)?;
        }
        Ok(task)
    }

    fn report_pending(&self, run: &Run, task: &TaskStatus) -> Result<bool> {
        if self.config.is_some()
            && matches!(task.status.as_str(), "queued" | "assigned" | "running")
        {
            println!(
                "{}",
                json!({"run_id":run.run_id,"status":"pending","task":task})
            );
            return Ok(true);
        }
        Ok(false)
    }
}

fn write_json(directory: &Path, name: &str, value: &impl Serialize) -> Result<()> {
    let mut file = NamedTempFile::new_in(directory)?;
    serde_json::to_writer(&mut file, value)?;
    file.as_file().sync_all()?;
    file.persist(directory.join(name))?;
    File::open(directory)?.sync_all()?;
    Ok(())
}

fn record_id(field: &mut Option<String>, id: &str) -> Result<()> {
    ensure!(
        field.as_deref().is_none_or(|saved| saved == id),
        "workflow checkpoint disagrees with the Runtime"
    );
    *field = Some(id.to_owned());
    Ok(())
}

fn require_completed(task: &TaskStatus) -> Result<()> {
    ensure!(
        task.status == "completed",
        "task {} is {} ({}) {}",
        task.task_id,
        task.status,
        task.attention.join(", "),
        task.reason.as_deref().unwrap_or("")
    );
    Ok(())
}

fn output(command: &mut Command) -> Result<Vec<u8>> {
    let response = command
        .output()
        .with_context(|| format!("run {:?}", command.get_program()))?;
    ensure!(
        response.status.success(),
        "{:?} failed: {}",
        command.get_program(),
        String::from_utf8_lossy(&response.stderr).trim()
    );
    Ok(response.stdout)
}

fn run_json<T: DeserializeOwned>(command: &mut Command) -> Result<T> {
    serde_json::from_slice(&output(command)?).context("unexpected Runtime CLI response")
}
