mod recovery;

pub(crate) use self::recovery::recover;

use std::fs;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::json;
use tokio::time::{Instant, timeout, timeout_at};

use crate::codex::{Codex, CompletedTurn};
use crate::contracts::{FileEdits, Settlement, TaskSpec, sha256};
use crate::store::{RecordedTask, RecoveryContext, Store, TaskStatus};
use crate::workspace::{Workspace, repository_root};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);

pub async fn run(
    store: &mut Store,
    spec: &TaskSpec,
    socket: &Path,
    namespace: &str,
    turn_timeout: Duration,
) -> Result<TaskStatus> {
    let spec_json = serde_json::to_string(spec)?;
    let spec_hash = sha256(spec_json.as_bytes());
    if let Some(task) = store.by_submission(&spec.idempotency_key)? {
        verify_spec(&task, &spec_hash)?;
        if task.phase != "settling" {
            return store.status(&task.view.task_id);
        }
    }

    let Some(runner_lock) = store.try_lock_runner()? else {
        let task = store
            .by_submission(&spec.idempotency_key)?
            .context("another task is using this Runtime")?;
        verify_spec(&task, &spec_hash)?;
        return store.status(&task.view.task_id);
    };

    // Read the record again while holding the runner lock. A prior invocation may
    // have finished, or fallen out of the connection while we acquired it.
    if let Some(task) = store.by_submission(&spec.idempotency_key)? {
        verify_spec(&task, &spec_hash)?;
        let task_id = &task.view.task_id;
        if task.phase == "settling" {
            resume_settlement(store, &task)?;
        }
        drop(runner_lock);
        return store.status(task_id);
    }

    ensure!(
        !namespace.trim().is_empty(),
        "history namespace must not be empty"
    );
    let socket = private_socket(socket)?;
    let task_id = store.create_task(spec, &spec_json, &spec_hash)?;
    execute(store, &task_id, spec, &socket, namespace, turn_timeout).await?;
    Ok(store.task(&task_id)?.view)
}

async fn execute(
    store: &mut Store,
    task_id: &str,
    spec: &TaskSpec,
    socket: &Path,
    namespace: &str,
    turn_timeout: Duration,
) -> Result<()> {
    let (workspace, before, prompt) = match prepare(store, task_id, spec) {
        Ok(prepared) => prepared,
        Err(error) => return store.fail(task_id, &format!("Preparation failed: {error:#}"), None),
    };
    let mut codex = match timeout(CONTROL_TIMEOUT, Codex::connect(socket)).await {
        Ok(Ok(client)) => client,
        Ok(Err(error)) => {
            return store.fail(task_id, &format!("Connection failed: {error:#}"), None);
        }
        Err(_) => return store.fail(task_id, "App Server handshake timed out", None),
    };
    let Some(codex_home) = codex.codex_home.clone() else {
        return store.fail(task_id, "App Server did not report its history home", None);
    };
    let recovery = RecoveryContext {
        namespace: namespace.to_owned(),
        codex_home,
        workspace: workspace.path.clone(),
        before,
    };
    store.start_thread_creation(task_id, &workspace.repo)?;
    let thread = match timeout(CONTROL_TIMEOUT, codex.create_thread(&workspace.path)).await {
        Ok(Ok(thread)) => thread,
        Ok(Err(error)) => {
            return store.hold(task_id, "thread_creation_unknown", &format!("{error:#}"));
        }
        Err(_) => {
            return store.hold(
                task_id,
                "thread_creation_unknown",
                "Thread creation timed out",
            );
        }
    };
    if !thread.read_only {
        return store.fail(
            task_id,
            "App Server did not confirm a fresh read-only thread",
            None,
        );
    }
    if let Err(error) = store.bind_thread(task_id, &thread.id) {
        return store.hold(task_id, "thread_identity_conflict", &format!("{error:#}"));
    }
    store.start_dispatch(task_id, &recovery)?;

    let deadline = Instant::now() + turn_timeout;
    let started = match timeout_at(
        deadline,
        codex.start_turn(&thread.id, &workspace.path, &prompt),
    )
    .await
    {
        Ok(Ok(started)) => started,
        Ok(Err(error)) => return store.hold(task_id, "delivery_unknown", &format!("{error:#}")),
        Err(_) => {
            return store.hold(
                task_id,
                "delivery_unknown",
                "Turn acknowledgement timed out",
            );
        }
    };
    store.bind_turn(task_id, &started.id)?;
    let completed = match timeout_at(deadline, codex.wait_for_turn(&thread.id, started)).await {
        Ok(Ok(completed)) => completed,
        Ok(Err(error)) => return store.hold(task_id, "execution_unknown", &format!("{error:#}")),
        Err(_) => {
            return store.hold(
                task_id,
                "execution_unknown",
                "Timed out waiting for the turn outcome",
            );
        }
    };
    settle_terminal(store, task_id, &workspace, recovery.before, completed)
}

fn settle_terminal(
    store: &mut Store,
    task_id: &str,
    workspace: &Workspace,
    before: FileEdits,
    completed: CompletedTurn,
) -> Result<()> {
    if completed.status != "completed" {
        let reason = completed
            .error
            .unwrap_or_else(|| format!("Codex turn {}", completed.status));
        return store.fail(task_id, &reason, Some(&completed.status));
    }

    let edits = match output_edits(completed.output.as_deref(), &before) {
        Ok(edits) => edits,
        Err(error) => {
            return store.fail(
                task_id,
                &format!("Invalid Codex output: {error:#}"),
                Some("completed"),
            );
        }
    };
    match workspace.read_files() {
        Ok(current) if current == before => {}
        Ok(_) => {
            return store.hold(
                task_id,
                "workspace_changed",
                "The files changed during the read-only turn",
            );
        }
        Err(error) => return store.hold(task_id, "workspace_changed", &format!("{error:#}")),
    }
    let settlement = Settlement { before, edits };
    store.begin_settlement(task_id, &settlement)?;
    finish(store, task_id, workspace, &settlement)
}

fn prepare(
    store: &Store,
    task_id: &str,
    spec: &TaskSpec,
) -> Result<(Workspace, FileEdits, String)> {
    let repo = repository_root(&spec.repo)?;
    let (patch, evaluation) = match &spec.input_changeset {
        Some(id) => {
            let artifact = store.artifact(id)?;
            ensure!(
                artifact.kind == "change_set",
                "input_changeset must refer to a ChangeSet"
            );
            let task = store.task(&artifact.task_id)?;
            ensure!(
                task.view.status == "completed"
                    && task.repo.as_ref() == Some(&repo)
                    && task.base_commit == spec.base_commit,
                "input ChangeSet requires a completed task from the same repository and base commit"
            );
            let evaluation = match &spec.evaluation {
                Some(id) => {
                    let report = store.artifact(id)?;
                    ensure!(
                        report.kind == "evaluation" && report.task_id == artifact.task_id,
                        "evaluation must belong to the task that produced the input ChangeSet"
                    );
                    Some(serde_json::from_slice::<serde_json::Value>(
                        &store.read_artifact(id)?,
                    )?)
                }
                None => None,
            };
            (Some(store.read_artifact(id)?), evaluation)
        }
        None => (None, None),
    };
    let workspace = Workspace::prepare(
        store.root(),
        task_id,
        &repo,
        &spec.base_commit,
        patch.as_deref(),
    )?;
    let before = workspace.read_files()?;
    let input = json!({"goal": spec.goal, "files": before, "evaluation": evaluation});
    let prompt = format!(
        concat!(
            "Prepare the proposed help.txt and prompt.md updates for the CLI fixture. ",
            "Return the full replacement text for each file as the two fields in the output schema. ",
            "Keep any unaffected content. All source text and the optional evaluation are provided ",
            "below. Perform the change in the JSON answer without using tools.\n\n{}"
        ),
        input
    );
    Ok((workspace, before, prompt))
}

fn output_edits(output: Option<&str>, before: &FileEdits) -> Result<FileEdits> {
    let edits: FileEdits = serde_json::from_str(output.context("no final structured answer")?)?;
    edits.validate()?;
    ensure!(edits != *before, "no changes to help.txt or prompt.md");
    Ok(edits)
}

fn resume_settlement(store: &mut Store, task: &RecordedTask) -> Result<()> {
    let settlement = serde_json::from_str(
        task.settlement_json
            .as_deref()
            .context("missing saved edits")?,
    )?;
    let repo = task.repo.clone().context("missing task repository")?;
    let task_id = &task.view.task_id;
    let workspace = Workspace::existing(store.root(), task_id, repo, &task.base_commit);
    finish(store, task_id, &workspace, &settlement)
}

fn finish(
    store: &mut Store,
    task_id: &str,
    workspace: &Workspace,
    settlement: &Settlement,
) -> Result<()> {
    let result = workspace
        .settle(settlement)
        .and_then(|patch| store.complete(task_id, &patch, &settlement.edits));
    match result {
        Ok(()) => Ok(()),
        Err(error) => store.hold(task_id, "settlement_pending", &format!("{error:#}")),
    }
}

fn verify_spec(task: &RecordedTask, spec_hash: &str) -> Result<()> {
    ensure!(
        task.spec_hash == spec_hash,
        "idempotency key already belongs to task {} with a different spec",
        task.view.task_id
    );
    Ok(())
}

fn private_socket(path: &Path) -> Result<PathBuf> {
    let path = path.canonicalize().context("resolve App Server socket")?;
    ensure!(
        path.metadata()?.file_type().is_socket(),
        "App Server path is not a Unix socket"
    );
    let directory = path.parent().context("socket has no parent directory")?;
    ensure!(
        fs::metadata(directory)?.permissions().mode() & 0o077 == 0,
        "use a dedicated App Server socket inside a private directory (0700)"
    );
    Ok(path)
}
