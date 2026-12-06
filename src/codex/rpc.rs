use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::UnixStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{WebSocketStream, client_async};

pub(super) struct RpcConnection {
    socket: WebSocketStream<UnixStream>,
    next_id: u64,
    pub(super) connection_id: String,
    interactive_thread: Option<String>,
    recovery_thread: Option<String>,
    deferred: Vec<Value>,
}

impl RpcConnection {
    pub(super) async fn open(path: &Path) -> Result<Self> {
        let stream = UnixStream::connect(path)
            .await
            .with_context(|| format!("connect to App Server at {}", path.display()))?;
        let (socket, _) = client_async("ws://localhost/", stream)
            .await
            .context("App Server WebSocket handshake")?;
        Ok(Self {
            socket,
            next_id: 1,
            connection_id: uuid::Uuid::new_v4().to_string(),
            interactive_thread: None,
            recovery_thread: None,
            deferred: Vec::new(),
        })
    }

    pub(super) fn take_deferred(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.deferred)
    }

    pub(super) fn interactive(&mut self, thread_id: &str) {
        self.interactive_thread = Some(thread_id.to_owned());
    }

    pub(super) fn observe_only(&mut self, thread_id: &str) {
        self.recovery_thread = Some(thread_id.to_owned());
    }

    pub(super) async fn request(&mut self, method: &str, params: Value) -> Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"method": method, "id": id, "params": params}))
            .await?;
        Ok(id)
    }

    pub(super) async fn response(
        &mut self,
        request_id: u64,
        keep_notification: impl Fn(&Value) -> bool,
    ) -> Result<(Value, Vec<Value>)> {
        let mut buffered = Vec::new();
        loop {
            let message = self.receive().await?;
            if message.get("method").is_none()
                && message.get("id").and_then(Value::as_u64) == Some(request_id)
            {
                if let Some(error) = message.get("error") {
                    let detail = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("RPC error");
                    bail!("{detail}");
                }
                return Ok((
                    message.get("result").context("RPC result missing")?.clone(),
                    buffered,
                ));
            }
            if keep_notification(&message) {
                ensure!(
                    buffered.len() < 256,
                    "too many events before the turn acknowledgement"
                );
                buffered.push(message);
            } else if self
                .interactive_thread
                .as_deref()
                .is_some_and(|thread| message["params"]["threadId"] == thread)
                && (human_method(&message) || message["method"] == "serverRequest/resolved")
            {
                ensure!(
                    self.deferred.len() < 256,
                    "too many pending requests during reconciliation"
                );
                self.deferred.push(message);
            }
        }
    }

    pub(super) async fn send(&mut self, message: Value) -> Result<()> {
        self.socket.send(Message::text(message.to_string())).await?;
        Ok(())
    }

    pub(super) async fn receive(&mut self) -> Result<Value> {
        loop {
            match self
                .socket
                .next()
                .await
                .context("App Server disconnected")??
            {
                Message::Text(text) => {
                    let message: Value =
                        serde_json::from_str(&text).context("invalid App Server JSON")?;
                    if let (Some(_), Some(id)) = (message.get("method"), message.get("id")) {
                        if human_method(&message)
                            && self.interactive_thread.as_deref().is_some_and(|thread| {
                                message.pointer("/params/threadId").and_then(Value::as_str)
                                    == Some(thread)
                            })
                        {
                            return Ok(message);
                        }
                        if let Some(thread_id) = &self.recovery_thread {
                            if message
                                .pointer("/params/threadId")
                                .and_then(Value::as_str)
                                .is_none_or(|owner| owner == thread_id)
                            {
                                anyhow::bail!(PendingRequest);
                            }
                            continue;
                        }
                        self.send(json!({
                            "id": id,
                            "error": {"code": -32601, "message": "Interactive requests are unavailable in this demo"}
                        })).await?;
                        continue;
                    }
                    return Ok(message);
                }
                Message::Ping(_) => self.socket.flush().await?,
                Message::Pong(_) => {}
                Message::Close(_) => bail!("App Server closed the connection"),
                _ => bail!("expected a JSON-RPC text frame from App Server"),
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct PendingRequest;

impl std::fmt::Display for PendingRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("App Server requested a human decision during recovery")
    }
}

impl std::error::Error for PendingRequest {}

pub(super) fn human_method(message: &Value) -> bool {
    (message["id"].is_i64() || message["id"].is_string())
        && matches!(
            message["method"].as_str(),
            Some(
                "item/tool/requestUserInput"
                    | "item/commandExecution/requestApproval"
                    | "item/fileChange/requestApproval"
            )
        )
}

pub(super) fn turn_notification(message: &Value, thread_id: &str) -> bool {
    message["params"]["threadId"].as_str() == Some(thread_id)
        && (matches!(
            message["method"].as_str(),
            Some(
                "turn/started"
                    | "turn/completed"
                    | "item/started"
                    | "item/completed"
                    | "serverRequest/resolved"
            )
        ) || human_method(message))
}
