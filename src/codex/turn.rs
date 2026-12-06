use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use super::{Codex, CompletedTurn, StartedTurn, required_id, rpc};

pub(crate) struct TurnEvents<'a> {
    thread_id: &'a str,
    turn_id: String,
    buffered: VecDeque<Value>,
    answers: Answers,
}

pub(crate) struct TurnMessage(Value);

pub(crate) enum TurnEvent {
    HumanRequest(HumanRequest),
    RequestResolved(Value),
    FileChangeStarted {
        item_id: String,
        changes: Vec<FileChange>,
    },
    Completed(TurnSnapshot),
}

pub(crate) struct HumanRequest {
    pub rpc_id: Value,
    pub method: String,
    pub params: Value,
    pub item_id: String,
}

impl HumanRequest {
    pub(crate) fn is_file_change_approval(&self) -> bool {
        self.method == "item/fileChange/requestApproval"
    }

    pub(crate) fn has_grant_root(&self) -> bool {
        !self.params["grantRoot"].is_null()
    }
}

pub(crate) struct FileChange {
    pub path: Option<PathBuf>,
    pub kind: FileChangeKind,
    pub is_move: bool,
}

#[derive(PartialEq, Eq)]
pub(crate) enum FileChangeKind {
    Add,
    Update,
    Delete,
    Unsupported,
}

impl FileChange {
    fn from_value(change: &Value) -> Self {
        let kind = &change["kind"];
        Self {
            path: change["path"].as_str().map(PathBuf::from),
            kind: match kind["type"].as_str() {
                Some("add") => FileChangeKind::Add,
                Some("update") => FileChangeKind::Update,
                Some("delete") => FileChangeKind::Delete,
                _ => FileChangeKind::Unsupported,
            },
            is_move: !kind["move_path"].is_null() || !kind["movePath"].is_null(),
        }
    }
}

impl Codex {
    pub(crate) fn turn_events<'a>(
        &mut self,
        thread_id: &'a str,
        turn: StartedTurn,
    ) -> TurnEvents<'a> {
        TurnEvents {
            thread_id,
            turn_id: turn.id,
            buffered: self
                .rpc
                .take_deferred()
                .into_iter()
                .chain(turn.buffered)
                .collect(),
            answers: Answers::default(),
        }
    }

    pub(crate) fn connection_id(&self) -> &str {
        &self.rpc.connection_id
    }

    pub(crate) async fn receive_turn_message(&mut self) -> Result<TurnMessage> {
        Ok(TurnMessage(self.rpc.receive().await?))
    }

    pub(crate) async fn interrupt(&mut self, thread_id: &str, turn_id: &str) -> Result<u64> {
        self.rpc
            .request(
                "turn/interrupt",
                json!({"threadId": thread_id, "turnId": turn_id}),
            )
            .await
    }

    pub(crate) async fn steer(
        &mut self,
        thread_id: &str,
        turn_id: &str,
        client_id: &str,
        input: &str,
    ) -> Result<u64> {
        self.rpc.request("turn/steer", json!({
            "threadId": thread_id, "expectedTurnId": turn_id, "clientUserMessageId": client_id,
            "input": [{"type": "text", "text": input}]
        })).await
    }

    pub(crate) async fn reply(&mut self, rpc_id: Value, result: Value) -> Result<()> {
        self.rpc.send(json!({"id": rpc_id, "result": result})).await
    }
}

impl TurnMessage {
    pub(crate) fn numeric_id(&self) -> Option<u64> {
        self.0["id"].as_u64()
    }

    pub(crate) fn is_response(&self) -> bool {
        self.0.get("method").is_none()
    }

    pub(crate) fn has_error(&self) -> bool {
        self.0.get("error").is_some()
    }

    pub(crate) fn result_turn_id(&self) -> Option<&str> {
        self.0["result"]["turnId"].as_str()
    }
}

impl TurnEvents<'_> {
    pub(crate) fn turn_id(&self) -> &str {
        &self.turn_id
    }

    pub(crate) fn next_buffered(&mut self) -> Option<TurnMessage> {
        self.buffered.pop_front().map(TurnMessage)
    }

    pub(crate) fn decode(&mut self, message: TurnMessage) -> Result<Option<TurnEvent>> {
        let TurnMessage(mut message) = message;
        let params = &message["params"];
        if params["threadId"].as_str() != Some(self.thread_id) {
            return Ok(None);
        }
        let own_turn = params["turnId"].as_str() == Some(self.turn_id());
        let Some(method) = message["method"].as_str() else {
            return Ok(None);
        };
        if rpc::human_method(&message) && own_turn {
            let Some(item_id) = params["itemId"].as_str().filter(|id| !id.is_empty()) else {
                return Ok(None);
            };
            let item_id = item_id.to_owned();
            let method = method.to_owned();
            return Ok(Some(TurnEvent::HumanRequest(HumanRequest {
                rpc_id: message["id"].take(),
                method,
                params: message["params"].take(),
                item_id,
            })));
        }

        let event = match method {
            "serverRequest/resolved" => {
                Some(TurnEvent::RequestResolved(params["requestId"].clone()))
            }
            "turn/started" => {
                ensure!(
                    required_id(&message, "/params/turn/id")? == self.turn_id,
                    "App Server started a different turn from its acknowledgement"
                );
                None
            }
            "item/started" if own_turn => params.get("item").and_then(|item| self.start_item(item)),
            "item/completed" if own_turn => {
                if let Some(item) = params.get("item") {
                    self.answers.add(item);
                }
                None
            }
            "turn/completed" if params["turn"]["id"].as_str() == Some(self.turn_id()) => Some(
                TurnEvent::Completed(TurnSnapshot(message["params"]["turn"].take())),
            ),
            _ => None,
        };
        Ok(event)
    }

    fn start_item(&mut self, item: &Value) -> Option<TurnEvent> {
        self.answers.observe(item, false);
        if item["type"] != "fileChange" {
            return None;
        }
        let item_id = item["id"].as_str()?.to_owned();
        let changes = item["changes"]
            .as_array()
            .into_iter()
            .flatten()
            .map(FileChange::from_value)
            .collect();
        Some(TurnEvent::FileChangeStarted { item_id, changes })
    }

    pub(crate) fn complete(self, snapshot: &TurnSnapshot) -> Result<CompletedTurn> {
        snapshot.complete(self.answers)
    }
}

pub(crate) struct TurnSnapshot(pub(super) Value);

impl TurnSnapshot {
    pub(crate) fn id(&self) -> Option<&str> {
        self.0["id"].as_str()
    }

    pub(crate) fn status(&self) -> Option<&str> {
        self.0["status"].as_str()
    }

    pub(crate) fn native_status(&self) -> &Value {
        &self.0["status"]
    }

    pub(super) fn items(&self) -> Option<&[Value]> {
        self.0["items"].as_array().map(Vec::as_slice)
    }

    pub(crate) fn client_message_ids(&self) -> impl Iterator<Item = &str> {
        self.items()
            .into_iter()
            .flatten()
            .filter(|item| item["type"] == "userMessage")
            .filter_map(|item| item["clientId"].as_str())
    }

    pub(crate) fn terminal_from_history(&self) -> Result<CompletedTurn> {
        let mut terminal = self.complete(Answers::default())?;
        terminal.writer_quiet &= self.0["itemsView"] == "full";
        Ok(terminal)
    }

    pub(super) fn complete(&self, mut answers: Answers) -> Result<CompletedTurn> {
        let status = self.status().context("missing turn status")?;
        ensure!(
            matches!(status, "completed" | "failed" | "interrupted"),
            "unrecognized terminal turn status: {status}"
        );
        for item in self.items().into_iter().flatten() {
            answers.add(item);
        }
        Ok(CompletedTurn {
            status: status.to_owned(),
            writer_quiet: answers.observed
                && !answers.unsafe_tool
                && answers.pending_writes.is_empty(),
            output: answers.final_answer.or(answers.unphased),
            error: self
                .0
                .pointer("/error/message")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }
}

#[derive(Default)]
pub(super) struct Answers {
    seen: HashSet<String>,
    pending_writes: HashSet<String>,
    unsafe_tool: bool,
    observed: bool,
    pub(super) final_answer: Option<String>,
    pub(super) unphased: Option<String>,
}

impl Answers {
    fn observe(&mut self, item: &Value, finished: bool) {
        self.observed = true;
        match item["type"].as_str() {
            Some("userMessage" | "agentMessage" | "reasoning" | "plan" | "contextCompaction") => {}
            Some("fileChange") => {
                if let Some(id) = item["id"].as_str() {
                    if finished
                        && matches!(
                            item["status"].as_str(),
                            Some("completed" | "failed" | "declined")
                        )
                    {
                        self.pending_writes.remove(id);
                    } else {
                        self.pending_writes.insert(id.to_owned());
                    }
                } else {
                    self.unsafe_tool = true;
                }
            }
            _ => self.unsafe_tool = true,
        }
    }

    pub(super) fn add(&mut self, item: &Value) {
        self.observe(item, true);
        if item.get("type").and_then(Value::as_str) != Some("agentMessage") {
            return;
        }
        let (Some(id), Some(text)) = (
            item.get("id").and_then(Value::as_str),
            item.get("text").and_then(Value::as_str),
        ) else {
            return;
        };
        let answer = match item.get("phase").and_then(Value::as_str) {
            Some("final_answer") => &mut self.final_answer,
            None => &mut self.unphased,
            _ => return,
        };
        if self.seen.insert(id.to_owned()) {
            *answer = Some(text.to_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writer_needs_complete_evidence_and_no_background_capable_tools() {
        let patch = json!({"id":"file","type":"fileChange","status":"completed"});
        let mut terminal =
            TurnSnapshot(json!({"status":"completed","itemsView":"summary","items":[patch]}));
        assert!(!terminal.terminal_from_history().unwrap().writer_quiet);
        terminal.0["itemsView"] = json!("full");
        assert!(terminal.terminal_from_history().unwrap().writer_quiet);
        terminal.0["items"][0]["status"] = json!("inProgress");
        assert!(!terminal.terminal_from_history().unwrap().writer_quiet);
        terminal.0["items"][0] =
            json!({"id":"shell","type":"commandExecution","status":"completed"});
        assert!(!terminal.terminal_from_history().unwrap().writer_quiet);
    }
}
