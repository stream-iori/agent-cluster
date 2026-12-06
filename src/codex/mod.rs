mod recovery;
mod rpc;

pub(crate) use self::rpc::PendingRequest;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use self::rpc::RpcConnection;

pub struct Codex {
    rpc: RpcConnection,
    pub codex_home: Option<PathBuf>,
}

pub struct Thread {
    pub id: String,
    pub read_only: bool,
}

pub struct StartedTurn {
    pub id: String,
    buffered: Vec<Value>,
}

pub struct CompletedTurn {
    pub status: String,
    pub output: Option<String>,
    pub error: Option<String>,
}

impl Codex {
    pub async fn connect(path: &Path) -> Result<Self> {
        let mut rpc = RpcConnection::open(path).await?;
        let request = rpc
            .request(
                "initialize",
                json!({
                    "clientInfo": {"name": "agent_cluster", "title": "Agent Cluster",
                                   "version": env!("CARGO_PKG_VERSION")}
                }),
            )
            .await?;
        let (identity, _) = rpc
            .response(request, |_| false)
            .await
            .context("initialize App Server")?;
        rpc.send(json!({"method": "initialized", "params": {}}))
            .await?;
        Ok(Self {
            rpc,
            codex_home: identity
                .get("codexHome")
                .and_then(Value::as_str)
                .filter(|home| !home.is_empty())
                .map(PathBuf::from),
        })
    }

    pub async fn create_thread(&mut self, cwd: &Path) -> Result<Thread> {
        let request = self
            .rpc
            .request(
                "thread/start",
                json!({"cwd": cwd, "sandbox": "read-only", "approvalPolicy": "never"}),
            )
            .await?;
        let (result, _) = self
            .rpc
            .response(request, |_| false)
            .await
            .context("create Codex thread")?;
        Ok(Thread {
            id: required_id(&result, "/thread/id")?,
            read_only: result.pointer("/sandbox/type").and_then(Value::as_str) == Some("readOnly")
                && result
                    .pointer("/sandbox/networkAccess")
                    .and_then(Value::as_bool)
                    == Some(false)
                && result.get("approvalPolicy").and_then(Value::as_str) == Some("never")
                && result
                    .pointer("/thread/status/type")
                    .and_then(Value::as_str)
                    != Some("active"),
        })
    }

    pub async fn start_turn(
        &mut self,
        thread_id: &str,
        cwd: &Path,
        prompt: &str,
    ) -> Result<StartedTurn> {
        let request = self.rpc
            .request(
                "turn/start",
                json!({
                    "threadId": thread_id,
                    "cwd": cwd,
                    "input": [{"type": "text", "text": prompt}],
                    "approvalPolicy": "never",
                    "sandboxPolicy": {"type": "readOnly", "networkAccess": false},
                    "outputSchema": {
                        "type": "object",
                        "properties": {"help_text": {"type": "string"}, "prompt_text": {"type": "string"}},
                        "required": ["help_text", "prompt_text"],
                        "additionalProperties": false
                    }
                }),
            )
            .await?;
        let (result, buffered) = self
            .rpc
            .response(request, |message| {
                message.pointer("/params/threadId").and_then(Value::as_str) == Some(thread_id)
                    && matches!(
                        message.get("method").and_then(Value::as_str),
                        Some("turn/started" | "turn/completed" | "item/completed")
                    )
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
    ) -> Result<CompletedTurn> {
        let mut buffered = started.buffered.into_iter();
        let mut answers = Answers::default();
        loop {
            let message = match buffered.next() {
                Some(notification) => notification,
                None => self.rpc.receive().await?,
            };
            if message.pointer("/params/threadId").and_then(Value::as_str) != Some(thread_id) {
                continue;
            }
            match message.get("method").and_then(Value::as_str) {
                Some("turn/started") => ensure!(
                    required_id(&message, "/params/turn/id")? == started.id,
                    "App Server started a different turn from its acknowledgement"
                ),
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
    final_answer: Option<String>,
    unphased: Option<String>,
}

impl Answers {
    fn add(&mut self, item: &Value) {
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
        output: answers.final_answer.or(answers.unphased),
        error: turn
            .pointer("/error/message")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}
