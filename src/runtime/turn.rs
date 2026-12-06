use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result};

use crate::codex::{Codex, CompletedTurn, FileChange, StartedTurn, TurnEvent, TurnMessage};
use crate::store::Store;

use super::task::TaskKind;

pub(super) async fn observe(
    store: &Store,
    task_id: &str,
    codex: &mut Codex,
    thread_id: &str,
    started: StartedTurn,
) -> Result<CompletedTurn> {
    let mut events = codex.turn_events(thread_id, started);
    let mut controls = PendingControls::default();
    let mut allowed_changes = HashMap::new();
    let mut poll = tokio::time::interval(Duration::from_millis(100));

    loop {
        let message = match events.next_buffered() {
            Some(message) => message,
            None => tokio::select! {
                biased;
                message = codex.receive_turn_message() => message?,
                _ = poll.tick() => {
                    controls.send_queued(store, task_id, codex, thread_id, events.turn_id()).await?;
                    continue;
                }
            },
        };
        if controls.handle_receipt(store, task_id, events.turn_id(), &message)? {
            continue;
        }
        match events.decode(message)? {
            Some(TurnEvent::HumanRequest(request)) => {
                let allowed = request.is_file_change_approval()
                    && !request.has_grant_root()
                    && allowed_changes
                        .get(&request.item_id)
                        .copied()
                        .unwrap_or(false);
                store.record_request(
                    task_id,
                    codex.connection_id(),
                    &request.rpc_id,
                    &request.method,
                    &request.params,
                    allowed,
                )?;
            }
            Some(TurnEvent::FileChangeStarted { item_id, changes }) => {
                let allowed = file_changes_allowed(store, task_id, &changes)?;
                allowed_changes.insert(item_id, allowed);
            }
            Some(TurnEvent::RequestResolved(request_id)) => {
                store.close_request(codex.connection_id(), &request_id)?;
            }
            Some(TurnEvent::Completed(snapshot)) => {
                store.reconcile_controls(task_id, snapshot.id(), snapshot.client_message_ids())?;
                return events.complete(&snapshot);
            }
            None => {}
        }
    }
}

pub(super) fn close_pending_controls(store: &Store, task_id: &str, terminal: bool) -> Result<()> {
    store.stale_requests(task_id)?;
    store.close_steers(task_id, terminal)
}

#[derive(Default)]
struct PendingControls {
    interrupt: Option<u64>,
    steer: Option<(u64, String)>,
}

impl PendingControls {
    async fn send_queued(
        &mut self,
        store: &Store,
        task_id: &str,
        codex: &mut Codex,
        thread_id: &str,
        turn_id: &str,
    ) -> Result<()> {
        if store.claim_interrupt(task_id)? {
            self.interrupt = Some(codex.interrupt(thread_id, turn_id).await?);
        }
        if self.steer.is_none()
            && let Some(action) = store.claim_steer(task_id, turn_id)?
        {
            let input = String::from_utf8(store.read_artifact(&action.artifact_id)?)?;
            let rpc_id = codex
                .steer(thread_id, turn_id, &action.action_id, &input)
                .await?;
            self.steer = Some((rpc_id, action.action_id));
        }
        if let Some(reply) = store.next_reply(task_id, codex.connection_id())? {
            codex.reply(reply.rpc_id, reply.result).await?;
            store.mark_reply_sent(&reply.request_id)?;
        }
        Ok(())
    }

    fn handle_receipt(
        &mut self,
        store: &Store,
        task_id: &str,
        turn_id: &str,
        message: &TurnMessage,
    ) -> Result<bool> {
        if let Some((rpc_id, action_id)) = &self.steer
            && message.is_response()
            && message.numeric_id() == Some(*rpc_id)
        {
            let state = if message.result_turn_id() == Some(turn_id) {
                "acknowledged"
            } else if message.has_error() {
                "rejected"
            } else {
                "delivery_unknown"
            };
            store.mark_steer(action_id, state)?;
            self.steer = None;
            return Ok(true);
        }
        if self.interrupt.is_some() && message.numeric_id() == self.interrupt {
            if message.has_error() {
                store.hold(
                    task_id,
                    "cancel_uncertain",
                    "App Server reported an interrupt error",
                )?;
            }
            self.interrupt = None;
            return Ok(true);
        }
        Ok(false)
    }
}

fn file_changes_allowed(store: &Store, task_id: &str, changes: &[FileChange]) -> Result<bool> {
    let saved = store
        .recovery_context(task_id)?
        .context("missing task workspace")?;
    let spec = store.stored_spec(task_id)?;
    let kind = TaskKind::from_spec(&spec, saved.writer);
    Ok(saved.writer
        && !changes.is_empty()
        && changes.iter().all(|change| {
            if change.is_move {
                return false;
            }
            let Some(path) = change.path.as_deref() else {
                return false;
            };
            let relative = path.strip_prefix(&saved.workspace).unwrap_or(path);
            kind.matches_write_scope(relative, &change.kind, &spec.write_paths)
        }))
}
