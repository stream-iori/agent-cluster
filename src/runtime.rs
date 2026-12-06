mod capacity;
mod check;
pub(crate) use check::run as check;
mod recovery;
mod repository;
mod supervisor;

pub(crate) use supervisor::serve;

pub(crate) use self::capacity::status as capacity_status;
pub(crate) use self::recovery::{reconcile_restored, recover};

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
    worker: &str,
    turn_timeout: Duration,
) -> Result<TaskStatus> {
    ensure!(
        spec.mode.legacy(),
        "repository modes use task submit with an authorized project"
    );
    let spec_json = serde_json::to_string(spec)?;
    let spec_hash = sha256(spec_json.as_bytes());
    if let Some(task) = store.by_submission("default", &spec.idempotency_key)? {
        verify_spec(&task, &spec_hash, worker)?;
        if task.phase != "settling" {
            return store.status(&task.view.task_id);
        }
    }

    let Some(runner_lock) = store.try_lock_runner(worker)? else {
        let task = store
            .by_submission("default", &spec.idempotency_key)?
            .context("another task is using this Runtime")?;
        verify_spec(&task, &spec_hash, worker)?;
        return store.status(&task.view.task_id);
    };

    // Read the record again while holding the runner lock. A prior invocation may
    // have finished, or fallen out of the connection while we acquired it.
    if let Some(task) = store.by_submission("default", &spec.idempotency_key)? {
        verify_spec(&task, &spec_hash, worker)?;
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
    let task_id = store.create_task(spec, &spec_json, &spec_hash, worker)?;
    execute(
        store,
        &task_id,
        spec,
        &socket,
        namespace,
        turn_timeout,
        None,
    )
    .await?;
    Ok(store.task(&task_id)?.view)
}

async fn execute(
    store: &mut Store,
    task_id: &str,
    spec: &TaskSpec,
    socket: &Path,
    namespace: &str,
    turn_timeout: Duration,
    connected: Option<Codex>,
) -> Result<()> {
    let (workspace, baseline, prompt) = match prepare(store, task_id, spec) {
        Ok(prepared) => prepared,
        Err(error) => return store.fail(task_id, &format!("Preparation failed: {error:#}"), None),
    };
    let mut codex = match connected {
        Some(codex) => codex,
        None => match timeout(CONTROL_TIMEOUT, Codex::connect(socket, spec.interactive)).await {
            Ok(Ok(client)) => client,
            Ok(Err(error)) => {
                return store.fail(task_id, &format!("Connection failed: {error:#}"), None);
            }
            Err(_) => return store.fail(task_id, "App Server handshake timed out", None),
        },
    };
    if store.cancellation_requested(task_id)? {
        return store.finish_cancellation(task_id, None);
    }
    let Some(codex_home) = codex.codex_home.clone() else {
        return store.fail(task_id, "App Server did not report its history home", None);
    };
    let recovery = RecoveryContext {
        namespace: namespace.to_owned(),
        codex_home,
        workspace: workspace.path.clone(),
        before: baseline.legacy,
        repo_before: baseline.repository,
        writer: spec.writer,
        interactive: spec.interactive,
    };
    store.start_thread_creation(task_id, &workspace.repo)?;
    let thread = match timeout(
        CONTROL_TIMEOUT,
        codex.create_thread(&workspace.path, spec.writer, spec.interactive),
    )
    .await
    {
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
    if !thread.policy_confirmed {
        return store.fail(
            task_id,
            "App Server did not confirm the requested sandbox and approval policy",
            None,
        );
    }
    if let Err(error) = store.bind_thread(task_id, &thread.id) {
        return store.hold(task_id, "thread_identity_conflict", &format!("{error:#}"));
    }
    let message_id = uuid::Uuid::new_v4().to_string();
    if !store.start_dispatch(task_id, &recovery, &message_id)? {
        return store.finish_cancellation(task_id, None);
    }

    let deadline = Instant::now() + turn_timeout;
    let started = match timeout_at(
        deadline,
        codex.start_turn(&thread, &workspace.path, &prompt, &message_id, spec),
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
    let result = timeout_at(
        deadline,
        codex.wait_for_turn(&thread.id, started, store, task_id),
    )
    .await;
    store.stale_requests(task_id)?;
    store.close_steers(task_id, result.as_ref().is_ok_and(Result::is_ok))?;
    let completed = match result {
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
    settle_terminal(store, task_id, &workspace, &recovery, completed)
}

fn settle_terminal(
    store: &mut Store,
    task_id: &str,
    workspace: &Workspace,
    recovery: &RecoveryContext,
    completed: CompletedTurn,
) -> Result<()> {
    let writer = recovery.writer;
    if writer && !completed.writer_quiet {
        return store.mark_recovery_observation(
            task_id,
            &completed.status,
            Some("writer_stop_unverified"),
            Some("Writer tool history does not establish that writes stopped"),
        );
    }
    if store.cancellation_requested(task_id)? {
        return store.finish_cancellation(task_id, Some(&completed.status));
    }
    if completed.status != "completed" {
        let reason = completed
            .error
            .unwrap_or_else(|| format!("Codex turn {}", completed.status));
        return store.fail(task_id, &reason, Some(&completed.status));
    }

    let spec = store.stored_spec(task_id)?;
    if !spec.mode.legacy() {
        return repository::settle(
            store,
            task_id,
            workspace,
            recovery
                .repo_before
                .as_ref()
                .context("missing repository baseline")?,
            &spec,
            completed,
        );
    }
    let before = recovery
        .before
        .clone()
        .context("missing legacy workspace baseline")?;
    if spec.choices {
        let unchanged = workspace.read_files().is_ok_and(|files| files == before);
        if !unchanged {
            return store.hold(task_id, "workspace_changed", "The choices worktree changed");
        }
        let parsed = completed
            .output
            .as_deref()
            .context("no final choices output")
            .and_then(crate::contracts::Choices::parse);
        return match parsed {
            Ok(choices) => match store.complete_choices(task_id, &choices) {
                Ok(true) => Ok(()),
                Ok(false) => store.finish_cancellation(task_id, Some("completed")),
                Err(error) => store.mark_recovery_observation(
                    task_id,
                    "completed",
                    Some("settlement_pending"),
                    Some(&format!("{error:#}")),
                ),
            },
            Err(error) => store.fail(
                task_id,
                &format!("Invalid choices output: {error:#}"),
                Some("completed"),
            ),
        };
    }
    let edits = match if writer {
        workspace.read_files()
    } else {
        output_edits(completed.output.as_deref(), &before)
    } {
        Ok(edits) => edits,
        Err(error) if writer => {
            return store.hold(task_id, "workspace_changed", &format!("{error:#}"));
        }
        Err(error) => {
            return store.fail(
                task_id,
                &format!("Invalid Codex output: {error:#}"),
                Some("completed"),
            );
        }
    };
    match workspace.read_files() {
        Ok(current) if &current == if writer { &edits } else { &before } => {}
        Ok(_) => {
            return store.hold(
                task_id,
                "workspace_changed",
                "The files changed during the read-only turn",
            );
        }
        Err(error) => return store.hold(task_id, "workspace_changed", &format!("{error:#}")),
    }
    if writer && before == edits {
        return store.fail(task_id, "Writer made no changes", Some("completed"));
    }
    let settlement = Settlement {
        before,
        edits,
        writer,
    };
    if !store.begin_settlement(task_id, &settlement)? {
        return store.finish_cancellation(task_id, Some("completed"));
    }
    finish(store, task_id, workspace, &settlement)
}

struct Baseline {
    legacy: Option<FileEdits>,
    repository: Option<crate::workspace::RepoSnapshot>,
}

fn prepare(store: &Store, task_id: &str, spec: &TaskSpec) -> Result<(Workspace, Baseline, String)> {
    let repo = repository_root(&spec.repo)?;
    let project = store.task(task_id)?.view.project_id;
    store.validate_task_inputs(&project, spec, &repo)?;
    let selected_choice = store.selected_choice(&project, spec)?;
    let patch = spec
        .input_changeset
        .as_deref()
        .map(|id| store.read_artifact(id))
        .transpose()?;
    let evaluation = spec
        .evaluation
        .as_deref()
        .map(|id| {
            Ok::<_, anyhow::Error>(serde_json::from_slice::<serde_json::Value>(
                &store.read_artifact(id)?,
            )?)
        })
        .transpose()?;
    let workspace = Workspace::prepare(
        store.root(),
        task_id,
        &repo,
        &spec.base_commit,
        patch.as_deref(),
        spec.mode.legacy(),
    )?;
    if !spec.mode.legacy() {
        let before = workspace.repo_snapshot()?;
        let prompt = repository::prompt(store, spec, &workspace, &before)?;
        return Ok((
            workspace,
            Baseline {
                legacy: None,
                repository: Some(before),
            },
            prompt,
        ));
    }
    let before = workspace.read_files()?;
    let input = json!({"goal": spec.goal, "scope": spec.scope, "files": before, "evaluation": evaluation,"selected_choice":selected_choice});
    let prompt = format!(
        concat!(
            "Prepare the proposed help.txt and prompt.md updates for the CLI fixture. ",
            "Return the full replacement text for each file as the two fields in the output schema. ",
            "Keep any unaffected content. All source text and the optional evaluation are provided ",
            "below. Apply changes only in the JSON answer. Keep tools read-only.\n\n{}"
        ),
        input
    );
    let prompt = if spec.choices {
        format!(
            "Return the question and choices as JSON using the requested schema. Use distinct short IDs made of letters, digits, hyphens or underscores. Do not change files. Request: {input}"
        )
    } else if spec.writer {
        format!(
            "Use apply_patch directly to edit only help.txt and prompt.md in this worktree. Do not use shell commands, background tools or subagents. Keep unaffected content. Task data: {input}"
        )
    } else if spec.interactive {
        format!(
            "If you need a decision, call request_user_input and wait for the reply before returning the required JSON. {prompt}"
        )
    } else {
        prompt
    };
    Ok((
        workspace,
        Baseline {
            legacy: Some(before),
            repository: None,
        },
        prompt,
    ))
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

fn verify_spec(task: &RecordedTask, spec_hash: &str, worker: &str) -> Result<()> {
    ensure!(
        task.spec_hash == spec_hash && task.view.worker_id == worker,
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

pub(crate) fn cancel(store: &mut Store, task_id: &str) -> Result<TaskStatus> {
    let status = store.request_cancel(task_id)?;
    if status.finished_at_ms.is_none()
        && let Some(_lock) = store.try_lock_runner(&status.runner_key())?
    {
        settle_unsent_cancel(store, task_id)?;
    }
    store.status(task_id)
}

pub(crate) fn abandon_preparation(store: &Store, id: &str) -> Result<TaskStatus> {
    let task = store.task(id)?;
    if task.view.reason_code == Some("preparation_abandoned") {
        return Ok(task.view);
    }
    let _lease = store
        .try_lock_runner(&task.view.runner_key())?
        .context("the task runner is still active")?;
    ensure!(
        matches!(task.phase.as_str(), "creating_thread" | "thread_ready"),
        "preparation cannot be proven finished"
    );
    let repo = task.repo.context("missing task repository")?;
    let workspace = Workspace::existing(store.root(), id, repo, &task.base_commit);
    if store.stored_spec(id)?.mode.legacy() {
        workspace.read_files()?;
    } else {
        workspace.repo_snapshot()?;
    }
    store.abandon_preparation(id)?;
    store.status(id)
}

fn settle_unsent_cancel(store: &mut Store, task_id: &str) -> Result<()> {
    let task = store.task(task_id)?;
    if matches!(task.phase.as_str(), "preparing" | "thread_ready")
        && store.cancellation_requested(task_id)?
    {
        store.finish_cancellation(task_id, None)?;
    }
    Ok(())
}
