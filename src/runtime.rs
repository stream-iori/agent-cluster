mod capacity;
mod check;
pub(crate) use check::run as check;
mod recovery;
mod repository;
mod settlement;
mod supervisor;
mod task;
mod turn;

pub(crate) use supervisor::serve;

pub(crate) use self::capacity::status as capacity_status;
pub(crate) use self::recovery::{reconcile_restored, recover};

use std::fs;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use tokio::time::{Instant, timeout, timeout_at};

use crate::codex::{Codex, StartedTurn, Thread, TurnOptions};
use crate::contracts::{TaskSpec, sha256};
use crate::store::{RecordedTask, RecoveryContext, Store, TaskStatus};
use crate::workspace::Workspace;

use self::task::{PreparedTask, WorkspaceBaseline};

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
            settlement::resume(store, &task)?;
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
    let prepared = match task::prepare(store, task_id, spec) {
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
    let Some(dispatched) = dispatch(
        store,
        task_id,
        &mut codex,
        spec,
        namespace,
        prepared,
        turn_timeout,
    )
    .await?
    else {
        return Ok(());
    };
    let DispatchedTask {
        workspace,
        recovery,
        thread_id,
        started,
        deadline,
    } = dispatched;
    let result = timeout_at(
        deadline,
        turn::observe(store, task_id, &mut codex, &thread_id, started),
    )
    .await;
    turn::close_pending_controls(store, task_id, result.as_ref().is_ok_and(Result::is_ok))?;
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
    settlement::record_terminal(store, task_id, &workspace, &recovery, completed)
}

struct DispatchedTask {
    workspace: Workspace,
    recovery: RecoveryContext,
    thread_id: String,
    started: StartedTurn,
    deadline: Instant,
}

async fn dispatch(
    store: &mut Store,
    task_id: &str,
    codex: &mut Codex,
    spec: &TaskSpec,
    namespace: &str,
    prepared: PreparedTask,
    turn_timeout: Duration,
) -> Result<Option<DispatchedTask>> {
    let PreparedTask {
        workspace,
        baseline,
        kind,
        prompt,
    } = prepared;
    if store.cancellation_requested(task_id)? {
        store.finish_cancellation(task_id, None)?;
        return Ok(None);
    }
    let Some(codex_home) = codex.codex_home.clone() else {
        store.fail(task_id, "App Server did not report its history home", None)?;
        return Ok(None);
    };
    let (before, repo_before) = match baseline {
        WorkspaceBaseline::CliFiles(files) => (Some(files), None),
        WorkspaceBaseline::Repository(snapshot) => (None, Some(snapshot)),
    };
    let recovery = RecoveryContext {
        namespace: namespace.to_owned(),
        codex_home,
        workspace: workspace.path.clone(),
        before,
        repo_before,
        writer: spec.writer,
        interactive: spec.interactive,
    };
    let Some(thread) = create_task_thread(
        store,
        task_id,
        codex,
        &workspace,
        spec.writer,
        spec.interactive,
    )
    .await?
    else {
        return Ok(None);
    };
    let message_id = uuid::Uuid::new_v4().to_string();
    // Recovery uses this ID to find the original turn if the start acknowledgement is lost.
    if !store.start_dispatch(task_id, &recovery, &message_id)? {
        store.finish_cancellation(task_id, None)?;
        return Ok(None);
    }

    let deadline = Instant::now() + turn_timeout;
    let options = TurnOptions {
        writer: spec.writer,
        interactive: spec.interactive,
        output_schema: kind.output_schema(),
    };
    let started = match timeout_at(
        deadline,
        codex.start_turn(&thread, &workspace.path, &prompt, &message_id, options),
    )
    .await
    {
        Ok(Ok(started)) => started,
        Ok(Err(error)) => {
            store.hold(task_id, "delivery_unknown", &format!("{error:#}"))?;
            return Ok(None);
        }
        Err(_) => {
            store.hold(
                task_id,
                "delivery_unknown",
                "Turn acknowledgement timed out",
            )?;
            return Ok(None);
        }
    };
    store.bind_turn(task_id, &started.id)?;
    Ok(Some(DispatchedTask {
        workspace,
        recovery,
        thread_id: thread.id,
        started,
        deadline,
    }))
}

async fn create_task_thread(
    store: &mut Store,
    task_id: &str,
    codex: &mut Codex,
    workspace: &Workspace,
    writer: bool,
    interactive: bool,
) -> Result<Option<Thread>> {
    store.start_thread_creation(task_id, &workspace.repo)?;
    let thread = match timeout(
        CONTROL_TIMEOUT,
        codex.create_thread(&workspace.path, writer, interactive),
    )
    .await
    {
        Ok(Ok(thread)) => thread,
        Ok(Err(error)) => {
            store.hold(task_id, "thread_creation_unknown", &format!("{error:#}"))?;
            return Ok(None);
        }
        Err(_) => {
            store.hold(
                task_id,
                "thread_creation_unknown",
                "Thread creation timed out",
            )?;
            return Ok(None);
        }
    };
    if !thread.policy_confirmed {
        store.fail(
            task_id,
            "App Server did not confirm the requested sandbox and approval policy",
            None,
        )?;
        return Ok(None);
    }
    if let Err(error) = store.bind_thread(task_id, &thread.id) {
        store.hold(task_id, "thread_identity_conflict", &format!("{error:#}"))?;
        return Ok(None);
    }
    Ok(Some(thread))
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
