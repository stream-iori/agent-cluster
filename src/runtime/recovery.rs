use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use tokio::time::timeout;

use crate::codex::{Codex, CompletedTurn, PendingRequest, StartedTurn};
use crate::store::{RecordedTask, RecoveryContext, Store, TaskStatus};
use crate::workspace::Workspace;

use super::{CONTROL_TIMEOUT, private_socket, resume_settlement, settle_terminal};

pub(crate) async fn recover(
    store: &mut Store,
    task_id: &str,
    socket: &Path,
    namespace: &str,
    turn_timeout: Duration,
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
    store.stale_requests(task_id)?;
    store.close_steers(task_id, false)?;
    super::settle_unsent_cancel(store, task_id)?;
    let task = store.task(task_id)?;
    if task.view.finished_at_ms.is_some() {
        return Ok(task.view);
    }
    if task.phase == "settling" {
        resume_settlement(store, &task)?;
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
            reattach(store, &task, socket, saved, turn_timeout).await?;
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
    wait: Duration,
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
    let result = timeout(wait, async {
        let socket = private_socket(socket)?;
        let mut codex =
            timeout(CONTROL_TIMEOUT, Codex::connect(&socket, saved.interactive)).await??;
        ensure!(
            codex.codex_home.as_ref() == Some(&saved.codex_home),
            "Codex history home differs from the recorded task"
        );
        if saved.interactive {
            codex.observe_human_requests(thread);
        }
        let turn = if let Some(turn) = &task.view.turn_id {
            turn.clone()
        } else {
            let client_id = store
                .dispatch_identity(task_id)?
                .context("dispatch has no persisted client identity")?;
            let turn = codex
                .find_dispatched_turn(thread, &saved.workspace, &client_id)
                .await?;
            store.bind_turn(task_id, &turn)?;
            turn
        };
        let turn = turn.as_str();
        let metadata_deadline = tokio::time::Instant::now() + CONTROL_TIMEOUT;
        let mut known = StartedTurn::known(turn);
        loop {
            let active = codex.inspect_thread(thread, &saved.workspace).await?;
            let snapshot = codex
                .read_turn(thread, &mut known, &saved.workspace)
                .await?;
            if snapshot["status"] != "inProgress" {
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
            if active {
                break;
            }
            // Thread metadata and turn history can advance at different times.
            ensure!(
                tokio::time::Instant::now() < metadata_deadline,
                "recorded turn lacks evidence of active execution"
            );
            tokio::time::sleep(Duration::from_millis(150)).await;
        }

        let mut subscribed = codex
            .subscribe_turn(
                thread,
                turn,
                &saved.workspace,
                saved.writer,
                saved.interactive,
            )
            .await?;
        subscribed.prepend(&mut known)?;
        let snapshot = codex
            .read_turn(thread, &mut subscribed, &saved.workspace)
            .await?;
        if snapshot["status"] != "inProgress" {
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

        store.reconcile_controls(task_id, &snapshot)?;
        subscribed.include_history(thread, &snapshot)?;
        store.mark_recovery_observation(task_id, "inProgress", None, None)?;
        store.retry_interrupt(task_id)?;
        let terminal = codex
            .wait_for_turn(thread, subscribed, store, task_id)
            .await?;
        if saved.writer
            || (terminal.status == "completed"
                && terminal.output.is_none()
                && !store.cancellation_requested(task_id)?)
        {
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
                snapshot["status"] == terminal.status,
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
    })
    .await;

    store.stale_requests(task_id)?;
    store.close_steers(task_id, result.as_ref().is_ok_and(Result::is_ok))?;
    match result {
        Ok(Ok(completed))
            if !saved.writer
                && completed.status == "completed"
                && completed.output.is_none()
                && !store.cancellation_requested(task_id)? =>
        {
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
            settle_terminal(
                store,
                task_id,
                &workspace,
                saved.before,
                saved.writer,
                completed,
            )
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
    snapshot: &serde_json::Value,
    writer: bool,
) -> Result<CompletedTurn> {
    store.reconcile_controls(task_id, snapshot)?;
    if snapshot["status"] == "completed" {
        store.mark_recovery_observation(
            task_id,
            "completed",
            Some("settlement_pending"),
            Some("Checking final output from history"),
        )?;
    }
    if writer {
        let mut completed = crate::codex::writer_terminal_from_history(snapshot)?;
        completed.output = None;
        return Ok(completed);
    }
    if store.cancellation_requested(task_id)? {
        return crate::codex::writer_terminal_from_history(snapshot);
    }
    codex.terminal_from_history(thread, turn, snapshot).await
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
        let mut client=Codex::connect(&socket,false).await?;
        ensure!(client.codex_home.as_ref()==Some(&saved.codex_home),"history home differs");
        client.inspect_thread(thread,&saved.workspace).await?;
        let turn=if let Some(id)=task.view.turn_id.clone(){id}else {
            let message=store.dispatch_identity(id)?.context("snapshot contains no dispatch identity")?;
            client.find_dispatched_turn(thread,&saved.workspace,&message).await?
        };
        let history=client.read_turn(thread,&mut StartedTurn::known(&turn),&saved.workspace).await?;
        Ok::<_,anyhow::Error>(serde_json::json!({"thread_id":thread,"turn_id":turn,"native_status":history["status"]}))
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
