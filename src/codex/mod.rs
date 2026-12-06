mod recovery;
mod rpc;

pub(crate) use self::rpc::PendingRequest;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use self::rpc::RpcConnection;

pub struct Codex {
    rpc: RpcConnection,
    pub codex_home: Option<PathBuf>,
    pub user_agent: Option<String>,
    pub platform_os: Option<String>,
}

pub struct Thread {
    pub id: String,
    pub policy_confirmed: bool,
    model: Option<String>,
}

pub struct StartedTurn {
    pub id: String,
    buffered: Vec<Value>,
}

pub struct CompletedTurn {
    pub status: String,
    pub output: Option<String>,
    pub error: Option<String>,
    pub writer_quiet: bool,
}

impl Codex {
    pub async fn connect(path: &Path, interactive: bool) -> Result<Self> {
        let mut rpc = RpcConnection::open(path).await?;
        let mut initialize = json!({"clientInfo": {"name": "agent_cluster", "title": "Agent Cluster", "version": env!("CARGO_PKG_VERSION")}});
        if interactive {
            initialize["capabilities"] = json!({"experimentalApi":true});
        }
        let request = rpc.request("initialize", initialize).await?;
        let (identity, _) = rpc
            .response(request, |_| false)
            .await
            .context("initialize App Server")?;
        rpc.send(json!({"method": "initialized", "params": {}}))
            .await?;
        Ok(Self {
            rpc,
            user_agent: identity["userAgent"].as_str().map(str::to_owned),
            platform_os: identity["platformOs"].as_str().map(str::to_owned),
            codex_home: identity
                .get("codexHome")
                .and_then(Value::as_str)
                .filter(|home| !home.is_empty())
                .map(PathBuf::from),
        })
    }

    pub async fn create_thread(
        &mut self,
        cwd: &Path,
        writer: bool,
        interactive: bool,
    ) -> Result<Thread> {
        let mut params = json!({"cwd": cwd, "sandbox": if writer {"workspace-write"} else {"read-only"}, "approvalPolicy": approval_policy(writer, interactive)});
        if writer {
            params["config"] = json!({"sandbox_workspace_write": {"exclude_tmpdir_env_var":true,"exclude_slash_tmp":true,"network_access":false}});
        }
        let request = self.rpc.request("thread/start", params).await?;
        let (result, _) = self
            .rpc
            .response(request, |_| false)
            .await
            .context("create Codex thread")?;
        Ok(Thread {
            id: required_id(&result, "/thread/id")?,
            model: result["model"].as_str().map(str::to_owned),
            policy_confirmed: confirms_policy(&result, cwd, writer, interactive)
                && result
                    .pointer("/thread/status/type")
                    .and_then(Value::as_str)
                    != Some("active"),
        })
    }

    pub async fn start_turn(
        &mut self,
        thread: &Thread,
        cwd: &Path,
        prompt: &str,
        message_id: &str,
        spec: &crate::contracts::TaskSpec,
    ) -> Result<StartedTurn> {
        let (writer, interactive) = (spec.writer, spec.interactive);
        let thread_id = &thread.id;
        if interactive {
            self.rpc.interactive(thread_id);
        }
        let sandbox = if writer {
            json!({"type":"workspaceWrite","writableRoots":[cwd],"excludeSlashTmp":true,"excludeTmpdirEnvVar":true,"networkAccess":false})
        } else {
            json!({"type":"readOnly","networkAccess":false})
        };
        let mut params = json!({"threadId":thread_id,"cwd":cwd,"input":[{"type":"text","text":prompt}],
            "approvalPolicy":approval_policy(writer,interactive),"sandboxPolicy":sandbox,"clientUserMessageId":message_id});
        if !writer {
            params["outputSchema"] = json!({"type":"object","properties":{"help_text":{"type":"string"},"prompt_text":{"type":"string"}},"required":["help_text","prompt_text"],"additionalProperties":false});
            if spec.mode == crate::contracts::TaskMode::RepoReview {
                params["outputSchema"] = json!({"type":"object","properties":{"summary":{"type":"string"},"findings":{"type":"array","items":{"type":"string"}}},
                    "required":["summary","findings"],"additionalProperties":false});
            }
            if spec.choices {
                params["outputSchema"] = json!({"type":"object","properties":{
                    "question":{"type":"string"},"options":{"type":"array","items":{"type":"object",
                    "properties":{"id":{"type":"string"},"label":{"type":"string"}},"required":["id","label"],"additionalProperties":false}}},
                    "required":["question","options"],"additionalProperties":false});
            }
            if interactive {
                params["collaborationMode"] = json!({"mode":"plan","settings":{"model":thread.model.as_deref().context("thread did not report a model")?}});
            }
        }
        let request = self.rpc.request("turn/start", params).await?;
        let (result, buffered) = self
            .rpc
            .response(request, |message| {
                message.pointer("/params/threadId").and_then(Value::as_str) == Some(thread_id)
                    && matches!(
                        message.get("method").and_then(Value::as_str),
                        Some(
                            "turn/started"
                                | "turn/completed"
                                | "item/started"
                                | "item/completed"
                                | "serverRequest/resolved"
                        )
                    )
                    || rpc::human_method(message)
                        && message.pointer("/params/threadId").and_then(Value::as_str)
                            == Some(thread_id)
            })
            .await
            .context("start Codex turn")?;
        Ok(StartedTurn {
            id: required_id(&result, "/turn/id")?,
            buffered,
        })
    }

    pub async fn wait_for_turn(
        &mut self,
        thread_id: &str,
        started: StartedTurn,
        store: &crate::store::Store,
        task_id: &str,
    ) -> Result<CompletedTurn> {
        let mut buffered = self.rpc.take_deferred().into_iter().chain(started.buffered);
        let mut answers = Answers::default();
        let mut controls = tokio::time::interval(std::time::Duration::from_millis(100));
        let mut interrupt = None;
        let mut steering = HashMap::new();
        let mut file_changes = HashMap::new();
        loop {
            let message = match buffered.next() {
                Some(notification) => notification,
                None => tokio::select! {
                    biased;
                    message = self.rpc.receive() => message?,
                    _ = controls.tick() => {
                        if store.claim_interrupt(task_id)? {
                            interrupt = Some(self.rpc.request("turn/interrupt", json!({
                                "threadId": thread_id, "turnId": started.id,
                            })).await?);
                        }
                        if steering.is_empty() && let Some(action) = store.claim_steer(task_id, &started.id)? {
                            let input = String::from_utf8(store.read_artifact(&action.artifact_id)?)?;
                            let rpc_id = self.rpc.request("turn/steer",json!({"threadId":thread_id,
                                "expectedTurnId":started.id,"clientUserMessageId":action.action_id,
                                "input":[{"type":"text","text":input}]})).await?;
                            steering.insert(rpc_id,action.action_id);
                        }
                        if let Some((id, reply)) = store.next_reply(task_id, &self.rpc.connection_id)? {
                            self.rpc.send(reply).await?;
                            store.mark_reply_sent(&id)?;
                        }
                        continue;
                    }
                },
            };
            if message.get("method").is_none()
                && let Some(id) = message["id"].as_u64().and_then(|id| steering.remove(&id))
            {
                let state = if message["result"]["turnId"] == started.id {
                    "acknowledged"
                } else if message.get("error").is_some() {
                    "rejected"
                } else {
                    "delivery_unknown"
                };
                store.mark_steer(&id, state)?;
                continue;
            }
            if interrupt.is_some() && message.get("id").and_then(Value::as_u64) == interrupt {
                if message.get("error").is_some() {
                    store.hold(
                        task_id,
                        "cancel_uncertain",
                        "App Server reported an interrupt error",
                    )?;
                }
                interrupt = None;
                continue;
            }
            if message.pointer("/params/threadId").and_then(Value::as_str) != Some(thread_id) {
                continue;
            }
            if rpc::human_method(&message) && message["params"]["turnId"] == started.id {
                let params = &message["params"];
                let Some(item_id) = params["itemId"].as_str().filter(|id| !id.is_empty()) else {
                    continue;
                };
                let allowed = message["method"] == "item/fileChange/requestApproval"
                    && params["grantRoot"].is_null()
                    && file_changes.get(item_id).is_some_and(|v| *v);
                store.record_request(task_id, &self.rpc.connection_id, &message, allowed)?;
                continue;
            }
            match message.get("method").and_then(Value::as_str) {
                Some("serverRequest/resolved") => {
                    store.close_request(&self.rpc.connection_id, &message["params"]["requestId"])?
                }
                Some("turn/started") => ensure!(
                    required_id(&message, "/params/turn/id")? == started.id,
                    "App Server started a different turn from its acknowledgement"
                ),
                Some("item/started")
                    if message.pointer("/params/turnId").and_then(Value::as_str)
                        == Some(&started.id) =>
                {
                    if let Some(item) = message.pointer("/params/item") {
                        answers.observe(item, false);
                        if item["type"] == "fileChange"
                            && let Some(id) = item["id"].as_str()
                        {
                            let saved = store
                                .recovery_context(task_id)?
                                .context("missing task workspace")?;
                            let workspace = saved.workspace;
                            let spec = store.stored_spec(task_id)?;
                            let allowed = saved.writer
                                && item["changes"].as_array().is_some_and(|changes| {
                                    !changes.is_empty()
                                        && changes.iter().all(|change| {
                                            let kind = change["kind"]["type"].as_str();
                                            let shape = if spec.mode.legacy() {
                                                kind == Some("update")
                                            } else {
                                                matches!(kind, Some("add" | "update" | "delete"))
                                            };
                                            shape
                                                && change["kind"]["move_path"].is_null()
                                                && change["kind"]["movePath"].is_null()
                                                && change["path"].as_str().is_some_and(|path| {
                                                    let path = Path::new(path);
                                                    let path = path
                                                        .strip_prefix(&workspace)
                                                        .unwrap_or(path);
                                                    if spec.mode.legacy() {
                                                        [
                                                            Path::new("help.txt"),
                                                            Path::new("prompt.md"),
                                                        ]
                                                        .contains(&path)
                                                    } else {
                                                        spec.write_paths
                                                            .iter()
                                                            .any(|entry| path == Path::new(entry))
                                                    }
                                                })
                                        })
                                });
                            file_changes.insert(id.to_owned(), allowed);
                        }
                    }
                }
                Some("item/completed")
                    if message.pointer("/params/turnId").and_then(Value::as_str)
                        == Some(&started.id) =>
                {
                    if let Some(item) = message.pointer("/params/item") {
                        answers.add(item);
                    }
                }
                Some("turn/completed")
                    if message.pointer("/params/turn/id").and_then(Value::as_str)
                        == Some(&started.id) =>
                {
                    let turn = &message["params"]["turn"];
                    store.reconcile_controls(task_id, turn)?;
                    return completed_turn(turn, answers);
                }
                _ => {}
            }
        }
    }
}

fn required_id(value: &Value, pointer: &str) -> Result<String> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .with_context(|| format!("missing App Server identity {pointer}"))
}

#[derive(Default)]
struct Answers {
    seen: HashSet<String>,
    pending_writes: HashSet<String>,
    unsafe_tool: bool,
    observed: bool,
    final_answer: Option<String>,
    unphased: Option<String>,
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

    fn add(&mut self, item: &Value) {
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

fn completed_turn(turn: &Value, mut answers: Answers) -> Result<CompletedTurn> {
    let status = turn
        .get("status")
        .and_then(Value::as_str)
        .context("missing turn status")?;
    ensure!(
        matches!(status, "completed" | "failed" | "interrupted"),
        "unrecognized terminal turn status: {status}"
    );
    if let Some(items) = turn.get("items").and_then(Value::as_array) {
        for item in items {
            answers.add(item);
        }
    }
    Ok(CompletedTurn {
        status: status.to_owned(),
        writer_quiet: answers.observed && !answers.unsafe_tool && answers.pending_writes.is_empty(),
        output: answers.final_answer.or(answers.unphased),
        error: turn
            .pointer("/error/message")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

fn approval_policy(writer: bool, interactive: bool) -> &'static str {
    if writer && interactive {
        "on-request"
    } else {
        "never"
    }
}

fn confirms_policy(result: &Value, cwd: &Path, writer: bool, interactive: bool) -> bool {
    let sandbox = &result["sandbox"];
    result["approvalPolicy"] == approval_policy(writer, interactive)
        && sandbox["networkAccess"] == false
        && if writer {
            result["cwd"].as_str().map(Path::new) == Some(cwd)
                && sandbox["type"] == "workspaceWrite"
                && sandbox["excludeSlashTmp"] == true
                && sandbox["excludeTmpdirEnvVar"] == true
                && sandbox["writableRoots"].as_array().is_some_and(|roots| {
                    roots
                        .iter()
                        .all(|root| root.as_str().map(Path::new) == Some(cwd))
                })
        } else {
            sandbox["type"] == "readOnly"
        }
}

pub(crate) fn writer_terminal_from_history(turn: &Value) -> Result<CompletedTurn> {
    let mut terminal = completed_turn(turn, Answers::default())?;
    terminal.writer_quiet &= turn["itemsView"] == "full";
    Ok(terminal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writer_needs_complete_evidence_and_no_background_capable_tools() {
        let patch = json!({"id":"file","type":"fileChange","status":"completed"});
        let summary = json!({"status":"completed","itemsView":"summary","items":[patch]});
        assert!(!writer_terminal_from_history(&summary).unwrap().writer_quiet);
        let mut terminal = summary;
        terminal["itemsView"] = json!("full");
        assert!(
            writer_terminal_from_history(&terminal)
                .unwrap()
                .writer_quiet
        );
        terminal["items"][0]["status"] = json!("inProgress");
        assert!(
            !writer_terminal_from_history(&terminal)
                .unwrap()
                .writer_quiet
        );
        terminal["items"][0] = json!({"id":"shell","type":"commandExecution","status":"completed"});
        assert!(
            !writer_terminal_from_history(&terminal)
                .unwrap()
                .writer_quiet
        );
    }
}
