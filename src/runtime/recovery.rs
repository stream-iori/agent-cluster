use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use tokio::time::{Instant, error::Elapsed, timeout};

use crate::codex::{Codex, CompletedTurn, PendingRequest, StartedTurn, TurnSnapshot};
use crate::store::{RecordedTask, RecoveryContext, Store, TaskStatus};
use crate::workspace::Workspace;

use super::{CONTROL_TIMEOUT, private_socket, settlement, turn};

pub(crate) enum RecoveryWait {
    Foreground(Duration),
    Resident { seconds: u64, connect_seconds: u64 },
}

impl RecoveryWait {
    fn for_record(self, saved: &RecoveryContext) -> (Duration, Duration) {
        match self {
            Self::Foreground(wait) => (wait, CONTROL_TIMEOUT),
            Self::Resident {
                seconds,
                connect_seconds,
            } => {
                let (wait, connect) =
                    saved
                        .execution_policy
                        .as_ref()
                        .map_or((seconds, connect_seconds), |policy| {
                            (
                                policy.recovery_timeout_seconds,
                                policy.recovery_connect_timeout_seconds,
                            )
                        });
                (Duration::from_secs(wait), Duration::from_secs(connect))
            }
        }
    }
}

pub(crate) async fn recover(
    store: &mut Store,
    task_id: &str,
    socket: &Path,
    namespace: &str,
    wait: RecoveryWait,
) -> Result<TaskStatus> {
    let task = store.task(task_id)?;
    if task.phase == "queued" {
        return Ok(task.view);
    }
    let status = task.view;
    if status.finished_at_ms.is_some() {
        return Ok(status);
    }
    let Some(lock) = store.try_lock_runner(&status.runner_key())? else {
        return store.status(task_id);
    };
    turn::close_pending_controls(store, task_id, false)?;
    super::settle_unsent_cancel(store, task_id)?;
    let task = store.task(task_id)?;
    if task.view.finished_at_ms.is_some() {
        return Ok(task.view);
    }
    if task.phase == "settling" {
        settlement::resume(store, &task)?;
    } else if task.view.thread_id.is_none() {
        if task.view.attention.is_empty() {
            store.hold(
                task_id,
                "recovery_required",
                "Task does not have a recorded thread",
            )?;
        }
    } else if let Some(saved) = store.recovery_context(task_id)? {
        if saved.namespace != namespace {
            store.hold(
                task_id,
                "recovery_required",
                "History namespace differs from the recorded task",
            )?;
        } else {
            reattach(store, &task, socket, saved, wait).await?;
        }
    } else {
        store.hold(
            task_id,
            "recovery_required",
            "Task has no saved recovery context",
        )?;
    }
    drop(lock);
    store.status(task_id)
}

async fn reattach(
    store: &mut Store,
    task: &RecordedTask,
    socket: &Path,
    saved: RecoveryContext,
    wait: RecoveryWait,
) -> Result<()> {
    let task_id = &task.view.task_id;
    let thread = task
        .view
        .thread_id
        .as_deref()
        .context("missing thread identity")?;
    let repo = task.repo.clone().context("missing task repository")?;
    let workspace = Workspace::existing(store.root(), task_id, repo, &task.base_commit);
    if saved.workspace != workspace.path {
        return store.hold(
            task_id,
            "recovery_required",
            "Worktree differs from the recorded task",
        );
    }
    let (wait, connect) = wait.for_record(&saved);
    let result = timeout(
        wait,
        observe_original_turn(store, task, socket, thread, &saved, connect),
    )
    .await;
    turn::close_pending_controls(store, task_id, result.as_ref().is_ok_and(Result::is_ok))?;
    record_recovery_result(store, task_id, &workspace, &saved, result)
}

async fn observe_original_turn(
    store: &Store,
    task: &RecordedTask,
    socket: &Path,
    thread: &str,
    saved: &RecoveryContext,
    connect: Duration,
) -> Result<CompletedTurn> {
    let task_id = &task.view.task_id;
    let socket = private_socket(socket)?;
    let mut codex = timeout(connect, Codex::connect(&socket, saved.interactive)).await??;
    ensure!(
        codex.codex_home.as_ref() == Some(&saved.codex_home),
        "Codex history home differs from the recorded task"
    );
    if saved.interactive {
        codex.observe_human_requests(thread);
    }
    let turn_id = resolve_turn_id(store, task, &mut codex, thread, &saved.workspace).await?;
    let mut known = StartedTurn::known(&turn_id);
    if let Some(snapshot) =
        read_until_active(&mut codex, thread, &saved.workspace, &mut known).await?
    {
        return read_terminal(
            store,
            task_id,
            &mut codex,
            thread,
            &mut known,
            &snapshot,
            saved.writer,
        )
        .await;
    }

    let mut subscribed = codex
        .subscribe_turn(
            thread,
            &turn_id,
            &saved.workspace,
            saved.writer,
            saved.interactive,
        )
        .await?;
    subscribed.prepend(&mut known)?;
    // The turn may have completed while the subscription was being established.
    let snapshot = codex
        .read_turn(thread, &mut subscribed, &saved.workspace)
        .await?;
    if snapshot.status() != Some("inProgress") {
        return read_terminal(
            store,
            task_id,
            &mut codex,
            thread,
            &mut subscribed,
            &snapshot,
            saved.writer,
        )
        .await;
    }
    store.reconcile_controls(task_id, snapshot.id(), snapshot.client_message_ids())?;
    subscribed.include_history(thread, &snapshot)?;
    store.mark_recovery_observation(task_id, "inProgress", None, None)?;
    store.retry_interrupt(task_id)?;
    let terminal = turn::observe(store, task_id, &mut codex, thread, subscribed).await?;
    if saved.writer || needs_final_output(store, task_id, &terminal)? {
        store.mark_recovery_observation(
            task_id,
            &terminal.status,
            Some("settlement_pending"),
            Some("Waiting for terminal evidence from history"),
        )?;
        let snapshot = codex
            .read_turn(thread, &mut known, &saved.workspace)
            .await?;
        ensure!(
            snapshot.status() == Some(&terminal.status),
            "terminal event and turn history disagree"
        );
        return read_terminal(
            store,
            task_id,
            &mut codex,
            thread,
            &mut known,
            &snapshot,
            saved.writer,
        )
        .await;
    }
    Ok(terminal)
}

async fn resolve_turn_id(
    store: &Store,
    task: &RecordedTask,
    codex: &mut Codex,
    thread: &str,
    workspace: &Path,
) -> Result<String> {
    if let Some(turn) = &task.view.turn_id {
        return Ok(turn.clone());
    }
    let task_id = &task.view.task_id;
    let client_id = store
        .dispatch_identity(task_id)?
        .context("dispatch has no persisted client identity")?;
    let turn = codex
        .find_dispatched_turn(thread, workspace, &client_id)
        .await?;
    store.bind_turn(task_id, &turn)?;
    Ok(turn)
}

async fn read_until_active(
    codex: &mut Codex,
    thread: &str,
    workspace: &Path,
    known: &mut StartedTurn,
) -> Result<Option<TurnSnapshot>> {
    let metadata_deadline = Instant::now() + CONTROL_TIMEOUT;
    loop {
        let active = codex.inspect_thread(thread, workspace).await?;
        let snapshot = codex.read_turn(thread, known, workspace).await?;
        if snapshot.status() != Some("inProgress") {
            return Ok(Some(snapshot));
        }
        if active {
            return Ok(None);
        }
        // Thread metadata and turn history can advance at different times.
        ensure!(
            Instant::now() < metadata_deadline,
            "recorded turn lacks evidence of active execution"
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

fn record_recovery_result(
    store: &mut Store,
    task_id: &str,
    workspace: &Workspace,
    saved: &RecoveryContext,
    result: Result<Result<CompletedTurn>, Elapsed>,
) -> Result<()> {
    match result {
        Ok(Ok(completed)) if !saved.writer && needs_final_output(store, task_id, &completed)? => {
            store.mark_recovery_observation(
                task_id,
                "completed",
                Some("settlement_pending"),
                Some("Final structured output is not available in history yet"),
            )
        }
        Ok(Ok(completed)) => {
            let recorded = store.task(task_id)?.view.native_status;
            if recorded.as_deref() == Some("completed") && completed.status != "completed" {
                return hold_unverified(
                    store,
                    task_id,
                    "Reported terminal status conflicts with the recorded completion",
                );
            }
            settlement::record_terminal(store, task_id, workspace, saved, completed)
        }
        Ok(Err(error)) if error.downcast_ref::<PendingRequest>().is_some() => {
            store.hold(task_id, "waiting_user_decision", &format!("{error:#}"))
        }
        Ok(Err(error)) => hold_unverified(store, task_id, &format!("{error:#}")),
        Err(_) => hold_unverified(store, task_id, "Timed out reconciling the original turn"),
    }
}

async fn read_terminal(
    store: &Store,
    task_id: &str,
    codex: &mut Codex,
    thread: &str,
    turn: &mut StartedTurn,
    snapshot: &TurnSnapshot,
    writer: bool,
) -> Result<CompletedTurn> {
    store.reconcile_controls(task_id, snapshot.id(), snapshot.client_message_ids())?;
    if snapshot.status() == Some("completed") {
        store.mark_recovery_observation(
            task_id,
            "completed",
            Some("settlement_pending"),
            Some("Checking final output from history"),
        )?;
    }
    if writer {
        let mut completed = snapshot.terminal_from_history()?;
        completed.output = None;
        return Ok(completed);
    }
    if store.cancellation_requested(task_id)? {
        return snapshot.terminal_from_history();
    }
    codex.terminal_from_history(thread, turn, snapshot).await
}

fn needs_final_output(store: &Store, task_id: &str, completed: &CompletedTurn) -> Result<bool> {
    Ok(completed.status == "completed"
        && completed.output.is_none()
        && !store.cancellation_requested(task_id)?)
}

fn hold_unverified(store: &Store, task_id: &str, reason: &str) -> Result<()> {
    let task = store.task(task_id)?;
    let attention = if task.view.native_status.as_deref() == Some("completed") {
        "settlement_pending"
    } else {
        "recovery_required"
    };
    store.hold(task_id, attention, reason)
}

pub(crate) async fn reconcile_restored(
    store: &Store,
    id: &str,
    config: &crate::config::Config,
) -> Result<serde_json::Value> {
    ensure!(store.is_quarantined(), "reconcile is for restored backups");
    let task = store.task(id)?;
    let evidence=timeout(CONTROL_TIMEOUT,async {
        let saved=store.recovery_context(id)?.context("snapshot contains no native recovery context")?;
        ensure!(saved.namespace==config.app_server.history_namespace,"history namespace differs");
        let thread=task.view.thread_id.as_deref().context("snapshot contains no native thread")?;
        let socket=private_socket(&config.app_server.socket_path)?;
        let mut client=timeout(Duration::from_secs(config.app_server.recovery_connect_seconds()),Codex::connect(&socket,false)).await??;
        ensure!(client.codex_home.as_ref()==Some(&saved.codex_home),"history home differs");
        client.inspect_thread(thread,&saved.workspace).await?;
        let turn=if let Some(id)=task.view.turn_id.clone(){id}else {
            let message=store.dispatch_identity(id)?.context("snapshot contains no dispatch identity")?;
            client.find_dispatched_turn(thread,&saved.workspace,&message).await?
        };
        let history=client.read_turn(thread,&mut StartedTurn::known(&turn),&saved.workspace).await?;
        Ok::<_,anyhow::Error>(serde_json::json!({"thread_id":thread,"turn_id":turn,"native_status":history.native_status()}))
    }).await;
    let observation = match evidence {
        Ok(Ok(value)) => value,
        Ok(Err(error)) => {
            serde_json::json!({"attention":"recovery_required","reason":format!("{error:#}")})
        }
        Err(_) => {
            serde_json::json!({"attention":"recovery_required","reason":"history read timed out"})
        }
    };
    Ok(serde_json::json!({"task_id":id,"state":"restore_quarantine","observation":observation}))
}
