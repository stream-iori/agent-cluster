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
pub(crate) use self::recovery::{RecoveryWait, reconcile_restored, recover};

use std::fs;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::json;
use tokio::time::{Instant, timeout, timeout_at};

use crate::codex::{Codex, StartedTurn, Thread, ThreadOptions, TurnOptions};
use crate::config::{ExecutionPolicy, ExecutionProfile};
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
        ExecutionTarget {
            socket: &socket,
            namespace,
            wait: turn_timeout,
        },
        None,
        ExecutionSettings::default(),
    )
    .await?;
    Ok(store.task(&task_id)?.view)
}

struct ExecutionTarget<'a> {
    socket: &'a Path,
    namespace: &'a str,
    wait: Duration,
}

#[derive(Default)]
struct ExecutionSettings {
    profile: ExecutionProfile,
    policy: Option<ExecutionPolicy>,
}

async fn execute(
    store: &mut Store,
    task_id: &str,
    spec: &TaskSpec,
    target: ExecutionTarget<'_>,
    connected: Option<Codex>,
    settings: ExecutionSettings,
) -> Result<()> {
    let mut prepared = match task::prepare(store, task_id, spec) {
        Ok(prepared) => prepared,
        Err(error) => return store.fail(task_id, &format!("Preparation failed: {error:#}"), None),
    };
    if let Some(policy) = &settings.policy {
        policy.append_context(&mut prepared.prompt);
    }
    let mut codex = match connected {
        Some(codex) => codex,
        None => match timeout(
            CONTROL_TIMEOUT,
            Codex::connect(target.socket, spec.interactive),
        )
        .await
        {
            Ok(Ok(client)) => client,
            Ok(Err(error)) => {
                return store.fail(task_id, &format!("Connection failed: {error:#}"), None);
            }
            Err(_) => return store.fail(task_id, "App Server handshake timed out", None),
        },
    };
    let Some(dispatched) =
        dispatch(store, task_id, &mut codex, spec, target, prepared, settings).await?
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
    target: ExecutionTarget<'_>,
    prepared: PreparedTask,
    settings: ExecutionSettings,
) -> Result<Option<DispatchedTask>> {
    let ExecutionSettings { profile, policy } = settings;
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
    let mut recovery = RecoveryContext {
        namespace: target.namespace.to_owned(),
        codex_home,
        workspace: workspace.path.clone(),
        before,
        repo_before,
        writer: spec.writer,
        interactive: spec.interactive,
        codex_profile: None,
        execution_policy: policy,
    };
    let (roles, revisions) = match profile.materialize_roles(store.root()) {
        Ok(roles) => roles,
        Err(error) => {
            return store
                .fail(
                    task_id,
                    &format!("Codex role preparation failed: {error:#}"),
                    None,
                )
                .map(|()| None);
        }
    };
    let roles = (!profile.subagents.is_empty()).then_some(roles);
    let requested = &profile.selection;
    let options = ThreadOptions {
        writer: spec.writer,
        interactive: spec.interactive,
        model: requested.model.as_deref(),
        reasoning_effort: requested.reasoning_effort.as_deref(),
        service_tier: requested.service_tier.as_deref(),
        roles,
    };
    let Some(thread) = create_task_thread(store, task_id, codex, &workspace, options).await? else {
        return Ok(None);
    };
    let settings_match = requested
        .model
        .as_ref()
        .is_none_or(|value| thread.model.as_ref() == Some(value))
        && requested
            .reasoning_effort
            .as_ref()
            .is_none_or(|value| thread.reasoning_effort.as_ref() == Some(value))
        && requested.service_tier.as_ref().is_none_or(|value| {
            thread.service_tier.as_ref() == Some(value)
                || (value == "default" && thread.service_tier.is_none())
        });
    if !settings_match {
        store.fail(
            task_id,
            "App Server did not confirm the requested Codex model settings",
            None,
        )?;
        return Ok(None);
    }
    if !profile.is_empty() {
        recovery.codex_profile = Some(json!({
            "requested": profile.selection,
            "thread_confirmed": {"model":thread.model, "reasoning_effort":thread.reasoning_effort, "service_tier":thread.service_tier},
            "subagents":profile.subagents,
            "role_revisions":revisions,
        }));
    }
    let message_id = uuid::Uuid::new_v4().to_string();
    // Recovery uses this ID to find the original turn if the start acknowledgement is lost.
    if !store.start_dispatch(task_id, &recovery, &message_id)? {
        store.finish_cancellation(task_id, None)?;
        return Ok(None);
    }

    let deadline = Instant::now() + target.wait;
    let options = TurnOptions {
        writer: spec.writer,
        interactive: spec.interactive,
        output_schema: kind.output_schema(),
        reasoning_effort: profile.selection.reasoning_effort.clone(),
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
    options: ThreadOptions<'_>,
) -> Result<Option<Thread>> {
    store.start_thread_creation(task_id, &workspace.repo)?;
    let thread = match timeout(
        CONTROL_TIMEOUT,
        codex.create_thread(&workspace.path, options),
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
