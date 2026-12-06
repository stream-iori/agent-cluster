use std::collections::HashSet;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use super::{Answers, Codex, CompletedTurn, StartedTurn, completed_turn};

impl Codex {
    pub(crate) fn observe_human_requests(&mut self, thread: &str) {
        self.rpc.interactive(thread);
    }

    pub(crate) async fn find_dispatched_turn(
        &mut self,
        thread: &str,
        workspace: &Path,
        client_id: &str,
    ) -> Result<String> {
        let id = self
            .rpc
            .request(
                "thread/read",
                json!({"threadId":thread,"includeTurns":true}),
            )
            .await?;
        let (result, _) = self.rpc.response(id, |_| false).await?;
        verify_thread(&result, thread, workspace)?;
        let turns = result["thread"]["turns"]
            .as_array()
            .context("turn history unavailable")?;
        let mut matched = turns.iter().filter(|turn| {
            turn["items"].as_array().is_some_and(|items| {
                items
                    .iter()
                    .any(|item| item["type"] == "userMessage" && item["clientId"] == client_id)
            })
        });
        let id = matched
            .next()
            .and_then(|turn| turn["id"].as_str())
            .filter(|id| !id.is_empty())
            .context("dispatch client message is absent from verified history")?;
        ensure!(
            matched.next().is_none(),
            "dispatch client message matches multiple turns"
        );
        Ok(id.to_owned())
    }

    pub async fn inspect_thread(&mut self, thread_id: &str, workspace: &Path) -> Result<bool> {
        self.rpc.observe_only(thread_id);
        let result = loop {
            let request = self
                .rpc
                .request("thread/read", json!({"threadId": thread_id}))
                .await?;
            match self.rpc.response(request, |_| false).await {
                Ok((result, _)) => break result,
                Err(error)
                    if error.to_string().contains("rollout at ")
                        && error.to_string().ends_with(" is empty") =>
                {
                    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                }
                Err(error) => return Err(error),
            }
        };
        verify_thread(&result, thread_id, workspace)?;
        Ok(result
            .pointer("/thread/status/type")
            .and_then(Value::as_str)
            == Some("active"))
    }

    pub async fn subscribe_turn(
        &mut self,
        thread_id: &str,
        turn_id: &str,
        workspace: &Path,
        writer: bool,
        interactive: bool,
    ) -> Result<StartedTurn> {
        if interactive {
            self.rpc.interactive(thread_id);
        }
        let mut turn = StartedTurn {
            id: turn_id.to_owned(),
            buffered: Vec::new(),
        };
        let result = self
            .recovery_request(
                "thread/resume",
                json!({
                    "threadId": thread_id, "excludeTurns": true
                }),
                thread_id,
                &mut turn,
            )
            .await?;
        verify_thread(&result, thread_id, workspace)?;
        ensure!(
            super::confirms_policy(&result, workspace, writer, interactive),
            "resumed thread did not confirm the recorded execution policy"
        );
        Ok(turn)
    }

    pub async fn read_turn(
        &mut self,
        thread_id: &str,
        turn: &mut StartedTurn,
        workspace: &Path,
    ) -> Result<Value> {
        let mut cursor = Value::Null;
        let mut seen = HashSet::new();
        loop {
            let page = match self
                .recovery_request(
                    "thread/turns/list",
                    json!({
                        "threadId": thread_id, "itemsView": "full", "cursor": cursor
                    }),
                    thread_id,
                    turn,
                )
                .await
            {
                Ok(page) => page,
                Err(error)
                    if cursor.is_null()
                        && error.to_string() == "list_turns is not supported yet" =>
                {
                    let legacy = self
                        .recovery_request(
                            "thread/read",
                            json!({
                                "threadId": thread_id, "includeTurns": true
                            }),
                            thread_id,
                            turn,
                        )
                        .await?;
                    verify_thread(&legacy, thread_id, workspace)?;
                    return legacy
                        .pointer("/thread/turns")
                        .and_then(Value::as_array)
                        .and_then(|items| {
                            items.iter().find(|entry| {
                                entry.get("id").and_then(Value::as_str) == Some(&turn.id)
                            })
                        })
                        .cloned()
                        .context("recorded turn is absent from history");
                }
                Err(error) => return Err(error),
            };
            let turns = page
                .get("data")
                .and_then(Value::as_array)
                .context("invalid turn history")?;
            if let Some(found) = turns
                .iter()
                .find(|entry| entry.get("id").and_then(Value::as_str) == Some(&turn.id))
            {
                return Ok(found.clone());
            }
            let next = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .context("recorded turn is absent from history")?;
            ensure!(
                seen.insert(next.to_owned()),
                "turn history repeated a cursor"
            );
            cursor = json!(next);
        }
    }

    pub async fn terminal_from_history(
        &mut self,
        thread_id: &str,
        turn: &mut StartedTurn,
        snapshot: &Value,
    ) -> Result<CompletedTurn> {
        let mut completed = completed_turn(snapshot, Answers::default())?;
        if completed.status != "completed" || completed.output.is_some() {
            return Ok(completed);
        }

        let mut cursor = Value::Null;
        let mut seen = HashSet::new();
        let mut answers = Answers::default();
        for event in &turn.buffered {
            if event.get("method").and_then(Value::as_str) == Some("item/completed")
                && event.pointer("/params/turnId").and_then(Value::as_str) == Some(&turn.id)
                && let Some(item) = event.pointer("/params/item")
            {
                answers.add(item);
            }
        }
        if answers.final_answer.is_some() {
            completed.output = answers.final_answer;
            return Ok(completed);
        }
        loop {
            let page = self
                .recovery_request(
                    "thread/items/list",
                    json!({
                        "threadId": thread_id, "turnId": turn.id, "sortDirection": "asc",
                        "deferOutput": false, "cursor": cursor
                    }),
                    thread_id,
                    turn,
                )
                .await?;
            for entry in page
                .get("data")
                .and_then(Value::as_array)
                .context("invalid item history")?
            {
                if entry.get("turnId").and_then(Value::as_str) == Some(&turn.id)
                    && let Some(item) = entry.get("item")
                {
                    answers.add(item);
                }
            }
            let Some(next) = page.get("nextCursor").and_then(Value::as_str) else {
                break;
            };
            ensure!(
                seen.insert(next.to_owned()),
                "item history repeated a cursor"
            );
            cursor = json!(next);
        }
        completed.output = answers.final_answer.or(answers.unphased);
        Ok(completed)
    }

    async fn recovery_request(
        &mut self,
        method: &str,
        params: Value,
        thread_id: &str,
        turn: &mut StartedTurn,
    ) -> Result<Value> {
        let id = self.rpc.request(method, params).await?;
        let (result, events) = self
            .rpc
            .response(id, |message| {
                message.pointer("/params/threadId").and_then(Value::as_str) == Some(thread_id)
                    && matches!(
                        message.get("method").and_then(Value::as_str),
                        Some(
                            "item/started"
                                | "item/completed"
                                | "turn/started"
                                | "turn/completed"
                                | "serverRequest/resolved"
                        )
                    )
                    || super::rpc::human_method(message)
                        && message.pointer("/params/threadId").and_then(Value::as_str)
                            == Some(thread_id)
            })
            .await?;
        ensure!(
            turn.buffered.len() + events.len() <= 256,
            "too many buffered recovery events"
        );
        let mut deferred = self.rpc.take_deferred();
        deferred.extend(events);
        turn.buffered.extend(deferred);
        Ok(result)
    }
}

impl StartedTurn {
    pub fn prepend(&mut self, previous: &mut Self) -> Result<()> {
        ensure!(
            previous.id == self.id && previous.buffered.len() + self.buffered.len() <= 256,
            "invalid observation backlog during subscription"
        );
        previous.buffered.append(&mut self.buffered);
        self.buffered = std::mem::take(&mut previous.buffered);
        Ok(())
    }

    pub fn known(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            buffered: Vec::new(),
        }
    }

    pub fn include_history(&mut self, thread_id: &str, turn: &Value) -> Result<()> {
        if let Some(items) = turn.get("items").and_then(Value::as_array) {
            ensure!(
                self.buffered.len() + items.len() <= 256,
                "too many buffered turn items"
            );
            let mut history: Vec<_> = items
                .iter()
                .map(|item| {
                    json!({
                        "method": if item["type"]=="fileChange" && item["status"]=="inProgress" { "item/started" } else { "item/completed" },
                        "params": { "threadId": thread_id, "turnId": self.id, "item": item }
                    })
                })
                .collect();
            history.append(&mut self.buffered);
            self.buffered = history;
        }
        Ok(())
    }
}

fn verify_thread(result: &Value, thread_id: &str, workspace: &Path) -> Result<()> {
    ensure!(
        result.pointer("/thread/id").and_then(Value::as_str) == Some(thread_id)
            && result
                .pointer("/thread/cwd")
                .and_then(Value::as_str)
                .map(Path::new)
                == Some(workspace)
            && result.pointer("/thread/ephemeral").and_then(Value::as_bool) != Some(true),
        "App Server thread identity or workspace differs from the recorded task"
    );
    Ok(())
}
